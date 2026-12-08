//! Native Linux Wayland windowing, keyboard (`xkbcommon` + dead-key compose + repeat),
//! pointer, cursors, clipboard, primary selection, file drag-and-drop, KDE blur,
//! fractional scaling, IME (`text-input-v3`), `xdg-activation-v1`, and frame callbacks.

use std::collections::HashMap;
use std::ffi::{CStr, OsString, c_void};
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use wayland_client::backend::ObjectId;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::WlDataDeviceManager;
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_data_source::{self, WlDataSource};
use wayland_client::protocol::wl_keyboard::{self, KeyState, WlKeyboard};
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::{self, Axis as WlAxis, ButtonState, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, Capability, WlSeat};
use wayland_client::protocol::wl_shm::WlShm;
use wayland_client::protocol::wl_surface::{self, WlSurface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_cursor::CursorTheme;
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::{
    Shape as CursorShape, WpCursorShapeDeviceV1,
};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_manager_v1::WpCursorShapeManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::{self, WpFractionalScaleV1};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1;
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_device_v1::{
    self, ZwpPrimarySelectionDeviceV1,
};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::{
    self, ZwpPrimarySelectionOfferV1,
};
use wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_source_v1::{
    self, ZwpPrimarySelectionSourceV1,
};
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3;
use wayland_protocols::wp::text_input::zv3::client::zwp_text_input_v3::{self, ZwpTextInputV3};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_decoration_manager_v1::ZxdgDecorationManagerV1;
use wayland_protocols::xdg::decoration::zv1::client::zxdg_toplevel_decoration_v1::{
    self, Mode as DecoMode, ZxdgToplevelDecorationV1,
};
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::{
    self, ResizeEdge as XdgResizeEdge, State as XdgState, XdgToplevel,
};
use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};
use wayland_protocols_plasma::blur::client::org_kde_kwin_blur::OrgKdeKwinBlur;
use wayland_protocols_plasma::blur::client::org_kde_kwin_blur_manager::OrgKdeKwinBlurManager;
use xkbcommon::xkb;

use crate::ui_types::{
    CursorStyle, GraphicalEnvironment, Keystroke, Modifiers, MouseButton, ResizeEdge, Tiling, WindowDecorations,
};

/// Unique handle assigned to each native Wayland window.
pub type WindowId = u64;

/// Events delivered from the Wayland compositor to the application loop.
#[derive(Debug)]
pub enum PlatformEvent {
    Configure {
        window: WindowId,
        width: u32,
        height: u32,
        scale: f32,
        maximized: bool,
        fullscreen: bool,
        activated: bool,
        tiling: Tiling,
        server_decorations: bool,
    },
    CloseRequested(WindowId),
    FrameReady {
        window: WindowId,
        at: Instant,
    },
    KeyDown {
        window: WindowId,
        stroke: Keystroke,
        text: Option<String>,
        repeat: bool,
    },
    KeyUp {
        window: WindowId,
        stroke: Keystroke,
    },
    ModifiersChanged {
        window: WindowId,
        modifiers: Modifiers,
    },
    ImePreedit {
        window: WindowId,
        text: Option<String>,
    },
    ImeCommit {
        window: WindowId,
        text: String,
    },
    PointerMove {
        window: WindowId,
        x: f32,
        y: f32,
    },
    PointerLeave(WindowId),
    PointerButton {
        window: WindowId,
        button: MouseButton,
        pressed: bool,
        x: f32,
        y: f32,
        click_count: u8,
    },
    PointerScroll {
        window: WindowId,
        #[allow(dead_code)]
        dx: f32,
        dy: f32,
        lines: bool,
    },
    DropFiles {
        window: WindowId,
        paths: Vec<PathBuf>,
    },
}

/// Parameters for creating a new top-level Wayland window.
pub struct WindowSpec {
    pub width: u32,
    pub height: u32,
    pub min_width: u32,
    pub min_height: u32,
    pub title: String,
    pub app_id: String,
    pub decorations: WindowDecorations,
    pub maximized: bool,
    pub fullscreen: bool,
}

/// Wayland display connection and owned state for all open windows.
pub struct WaylandDisplay {
    pub env: GraphicalEnvironment,
    conn: Connection,
    queue: EventQueue<WlState>,
    qh: QueueHandle<WlState>,
    state: WlState,
    next_window_id: WindowId,
}

impl WaylandDisplay {
    pub fn connect(env: GraphicalEnvironment) -> Result<Self, String> {
        let conn = if let Some(ref wd) = env.wayland_display {
            let path = if std::path::Path::new(wd).is_absolute() {
                PathBuf::from(wd)
            } else {
                let rt = env
                    .xdg_runtime_dir
                    .clone()
                    .or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))
                    .ok_or_else(|| "XDG_RUNTIME_DIR is not set".to_string())?;
                PathBuf::from(rt).join(wd)
            };
            let stream = std::os::unix::net::UnixStream::connect(&path)
                .map_err(|e| format!("can't connect to Wayland display {}: {e}", path.display()))?;
            Connection::from_socket(stream).map_err(|e| format!("Wayland handshake failed: {e}"))?
        } else {
            Connection::connect_to_env().map_err(|e| format!("can't connect to Wayland display: {e}"))?
        };

        let (globals, mut queue) =
            registry_queue_init::<WlState>(&conn).map_err(|e| format!("Wayland registry init failed: {e}"))?;
        let qh = queue.handle();

        let compositor: WlCompositor = globals
            .bind(&qh, 4..=6, ())
            .or_else(|_| globals.bind(&qh, 1..=3, ()))
            .map_err(|e| format!("wl_compositor unavailable: {e}"))?;
        let wm_base: XdgWmBase = globals
            .bind(&qh, 2..=6, ())
            .or_else(|_| globals.bind(&qh, 1..=1, ()))
            .map_err(|e| format!("xdg_wm_base unavailable: {e}"))?;
        let shm: Option<WlShm> = globals.bind(&qh, 1..=1, ()).ok();
        let seat: Option<WlSeat> = globals.bind(&qh, 5..=9, ()).or_else(|_| globals.bind(&qh, 1..=4, ())).ok();
        let deco_mgr: Option<ZxdgDecorationManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        let frac_mgr: Option<WpFractionalScaleManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
        let data_mgr: Option<WlDataDeviceManager> = globals.bind(&qh, 1..=3, ()).ok();
        let primary_mgr: Option<ZwpPrimarySelectionDeviceManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        let activation: Option<XdgActivationV1> = globals.bind(&qh, 1..=1, ()).ok();
        let blur_mgr: Option<OrgKdeKwinBlurManager> = globals.bind(&qh, 1..=1, ()).ok();
        let text_input_mgr: Option<ZwpTextInputManagerV3> = globals.bind(&qh, 1..=1, ()).ok();
        let cursor_shape_mgr: Option<WpCursorShapeManagerV1> = globals.bind(&qh, 1..=2, ()).ok();

        let data_device = seat.as_ref().and_then(|s| data_mgr.as_ref().map(|m| m.get_data_device(s, &qh, ())));
        let primary_device = seat.as_ref().and_then(|s| primary_mgr.as_ref().map(|m| m.get_device(s, &qh, ())));
        let text_input = seat.as_ref().and_then(|s| text_input_mgr.as_ref().map(|m| m.get_text_input(s, &qh, ())));

        let mut outputs = HashMap::new();
        for global in globals.contents().clone_list() {
            if global.interface == "wl_output" {
                let ver = global.version.min(4);
                let out: WlOutput = globals.registry().bind(global.name, ver, &qh, global.name);
                outputs.insert(global.name, OutputInfo { output: out, scale: 1, refresh_mhz: 60_000 });
            }
        }

        let xkb_ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let cursor_surface = Some(compositor.create_surface(&qh, ()));
        let pending_activation = env.activation_token.clone();

        let mut state = WlState {
            compositor,
            wm_base,
            shm,
            seat,
            deco_mgr,
            frac_mgr,
            viewporter,
            data_mgr,
            data_device,
            primary_mgr,
            primary_device,
            activation,
            blur_mgr,
            text_input,
            cursor_shape_mgr,
            cursor_shape_device: None,
            keyboard: None,
            pointer: None,
            outputs,
            windows: HashMap::new(),
            surface_to_win: HashMap::new(),
            events: Vec::new(),
            xkb_ctx,
            xkb_keymap: None,
            xkb_state: None,
            xkb_compose: None,
            modifiers: Modifiers::default(),
            kbd_focus: None,
            ptr_focus: None,
            ptr_pos: (0.0, 0.0),
            ptr_enter_serial: 0,
            last_input_serial: 0,
            last_click: None,
            repeat_delay: Duration::from_millis(400),
            repeat_interval: Duration::from_millis(33),
            repeat_key: None,
            axis_accum: (0.0, 0.0),
            axis_discrete: (0.0, 0.0),
            axis_v120: (0, 0),
            cursor_surface,
            cursor_theme: None,
            cursor_scale: 0,
            cursor_style: CursorStyle::Arrow,
            cursor_hidden: false,
            clipboard_text: String::new(),
            clipboard_source: None,
            clipboard_offer: None,
            primary_text: String::new(),
            primary_source: None,
            primary_offer: None,
            offer_mimes: HashMap::new(),
            primary_mimes: HashMap::new(),
            dnd_offer: None,
            dnd_window: None,
            ime_preedit: None,
            ime_commit: None,
            ime_window: None,
            pending_activation,
        };

        // Roundtrip once to bind keyboard/pointer capabilities and output refresh rates.
        queue.roundtrip(&mut state).map_err(|e| format!("Wayland roundtrip failed: {e}"))?;
        let _ = queue.roundtrip(&mut state);

        Ok(Self { env, conn, queue, qh, state, next_window_id: 1 })
    }

    pub fn raw_display_ptr(&self) -> *mut c_void {
        self.conn.backend().display_ptr().cast()
    }

    pub fn poll_fd(&self) -> RawFd {
        self.conn.as_fd().as_raw_fd()
    }

    pub fn give_activation_token(&mut self, token: String) {
        self.state.pending_activation = Some(token);
    }

    pub fn activate_window(&mut self, id: WindowId) {
        if let (Some(act), Some(win), Some(token)) =
            (self.state.activation.as_ref(), self.state.windows.get(&id), self.state.pending_activation.take())
        {
            act.activate(token, &win.surface);
            let _ = self.conn.flush();
        }
    }

    /// Creates a new window and waits for its initial `xdg_surface.configure` before returning.
    #[allow(clippy::type_complexity)]
    pub fn create_window(&mut self, spec: WindowSpec) -> Result<(WindowId, *mut c_void, (u32, u32, f32)), String> {
        let id = self.next_window_id;
        self.next_window_id += 1;

        let surface = self.state.compositor.create_surface(&self.qh, ());
        let xdg_surface = self.state.wm_base.get_xdg_surface(&surface, &self.qh, id);
        let toplevel = xdg_surface.get_toplevel(&self.qh, id);
        toplevel.set_title(spec.title);
        toplevel.set_app_id(spec.app_id);
        toplevel.set_min_size(spec.min_width as i32, spec.min_height as i32);

        let decoration = self.state.deco_mgr.as_ref().map(|mgr| {
            let d = mgr.get_toplevel_decoration(&toplevel, &self.qh, id);
            let wanted = match spec.decorations {
                WindowDecorations::Server => DecoMode::ServerSide,
                WindowDecorations::Client => DecoMode::ClientSide,
            };
            d.set_mode(wanted);
            d
        });

        let fractional = self.state.frac_mgr.as_ref().map(|m| m.get_fractional_scale(&surface, &self.qh, id));
        let viewport = self.state.viewporter.as_ref().map(|v| v.get_viewport(&surface, &self.qh, ()));

        if spec.maximized {
            toplevel.set_maximized();
        }
        if spec.fullscreen {
            toplevel.set_fullscreen(None);
        }

        let surf_ptr = surface.id().as_ptr().cast::<c_void>();
        let surf_id = surface.id();
        let entry = WlWindow {
            surface: surface.clone(),
            xdg_surface,
            toplevel,
            decoration,
            fractional,
            viewport,
            blur: None,
            frame_cb: None,
            width: spec.width.max(320),
            height: spec.height.max(180),
            pending_w: spec.width.max(320),
            pending_h: spec.height.max(180),
            scale: 1.0,
            has_fractional: false,
            configured: false,
            maximized: spec.maximized,
            fullscreen: spec.fullscreen,
            activated: false,
            tiling: Tiling::default(),
            server_deco: spec.decorations == WindowDecorations::Server && self.state.deco_mgr.is_some(),
            pending_max: spec.maximized,
            pending_full: spec.fullscreen,
            pending_act: false,
            pending_tiling: Tiling::default(),
            output_refresh_us: self.default_refresh_us(),
        };
        self.state.surface_to_win.insert(surf_id, id);
        self.state.windows.insert(id, entry);

        surface.commit();
        // Wait for initial configure so swapchain opens at the exact compositor size.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.state.windows.get(&id).is_some_and(|w| w.configured) {
            self.queue.roundtrip(&mut self.state).map_err(|e| format!("Wayland configure failed: {e}"))?;
            if Instant::now() >= deadline {
                break;
            }
        }
        if let Some(token) = self.state.pending_activation.take()
            && let Some(act) = self.state.activation.as_ref()
        {
            act.activate(token, &surface);
        }
        let win = &self.state.windows[&id];
        let dims = (win.width, win.height, win.scale);
        let _ = self.conn.flush();
        Ok((id, surf_ptr, dims))
    }

    pub fn destroy_window(&mut self, id: WindowId) {
        if let Some(win) = self.state.windows.remove(&id) {
            self.state.surface_to_win.remove(&win.surface.id());
            if self.state.kbd_focus == Some(id) {
                self.state.kbd_focus = None;
                self.state.repeat_key = None;
            }
            if self.state.ptr_focus == Some(id) {
                self.state.ptr_focus = None;
            }
            if let Some(b) = win.blur {
                b.release();
            }
            if let Some(f) = win.fractional {
                f.destroy();
            }
            if let Some(v) = win.viewport {
                v.destroy();
            }
            if let Some(d) = win.decoration {
                d.destroy();
            }
            win.toplevel.destroy();
            win.xdg_surface.destroy();
            win.surface.destroy();
            let _ = self.conn.flush();
        }
    }

    pub fn set_title(&self, id: WindowId, title: &str) {
        if let Some(win) = self.state.windows.get(&id) {
            win.toplevel.set_title(title.to_string());
        }
    }

    pub fn set_decorations(&self, id: WindowId, mode: WindowDecorations) {
        if let Some(win) = self.state.windows.get(&id)
            && let Some(d) = win.decoration.as_ref()
        {
            d.set_mode(match mode {
                WindowDecorations::Server => DecoMode::ServerSide,
                WindowDecorations::Client => DecoMode::ClientSide,
            });
        }
    }

    pub fn set_window_geometry(&self, id: WindowId, x: i32, y: i32, w: i32, h: i32) {
        if let Some(win) = self.state.windows.get(&id)
            && w > 0
            && h > 0
        {
            win.xdg_surface.set_window_geometry(x, y, w, h);
        }
    }

    pub fn set_surface_scale_and_viewport(&self, id: WindowId, logical_w: u32, logical_h: u32, scale: f32) {
        if let Some(win) = self.state.windows.get(&id) {
            if let Some(vp) = win.viewport.as_ref() {
                win.surface.set_buffer_scale(1);
                vp.set_destination(logical_w.max(1) as i32, logical_h.max(1) as i32);
            } else {
                win.surface.set_buffer_scale(scale.round().max(1.0) as i32);
            }
        }
    }

    /// Tells the compositor which region of the surface is opaque (enables direct scanout).
    pub fn set_opaque(&self, id: WindowId, opaque: bool, width: u32, height: u32) {
        if let Some(win) = self.state.windows.get(&id) {
            if opaque {
                let region = self.state.compositor.create_region(&self.qh, ());
                region.add(0, 0, width as i32, height as i32);
                win.surface.set_opaque_region(Some(&region));
                region.destroy();
            } else {
                win.surface.set_opaque_region(None);
            }
        }
    }

    /// Enables or clears KDE KWin background blur behind a translucent window.
    pub fn set_blur(&mut self, id: WindowId, enabled: bool, rect: (i32, i32, i32, i32)) {
        let Some(mgr) = self.state.blur_mgr.as_ref() else { return };
        let Some(win) = self.state.windows.get_mut(&id) else { return };
        if enabled && rect.2 > 0 && rect.3 > 0 {
            let blur = win.blur.get_or_insert_with(|| mgr.create(&win.surface, &self.qh, ()));
            let region = self.state.compositor.create_region(&self.qh, ());
            region.add(rect.0, rect.1, rect.2, rect.3);
            blur.set_region(Some(&region));
            blur.commit();
            region.destroy();
        } else if let Some(blur) = win.blur.take() {
            mgr.unset(&win.surface);
            blur.release();
        }
    }

    /// Arms a `wl_surface.frame` callback if none is already in flight.
    pub fn request_frame(&mut self, id: WindowId) {
        if let Some(win) = self.state.windows.get_mut(&id)
            && win.frame_cb.is_none()
        {
            win.frame_cb = Some(win.surface.frame(&self.qh, id));
        }
    }

    pub fn has_pending_frame(&self, id: WindowId) -> bool {
        self.state.windows.get(&id).is_some_and(|w| w.frame_cb.is_some())
    }

    #[allow(dead_code)]
    pub fn commit(&self, id: WindowId) {
        if let Some(win) = self.state.windows.get(&id) {
            win.surface.commit();
        }
    }

    pub fn minimize(&self, id: WindowId) {
        if let Some(win) = self.state.windows.get(&id) {
            win.toplevel.set_minimized();
        }
    }

    pub fn toggle_maximize(&self, id: WindowId) {
        if let Some(win) = self.state.windows.get(&id) {
            if win.maximized {
                win.toplevel.unset_maximized();
            } else {
                win.toplevel.set_maximized();
            }
        }
    }

    pub fn start_move(&self, id: WindowId) {
        if let (Some(win), Some(seat)) = (self.state.windows.get(&id), self.state.seat.as_ref()) {
            win.toplevel._move(seat, self.state.last_input_serial);
        }
    }

    pub fn start_resize(&self, id: WindowId, edge: ResizeEdge) {
        if let (Some(win), Some(seat)) = (self.state.windows.get(&id), self.state.seat.as_ref()) {
            let xdg_edge = match edge {
                ResizeEdge::Top => XdgResizeEdge::Top,
                ResizeEdge::Bottom => XdgResizeEdge::Bottom,
                ResizeEdge::Left => XdgResizeEdge::Left,
                ResizeEdge::Right => XdgResizeEdge::Right,
                ResizeEdge::TopLeft => XdgResizeEdge::TopLeft,
                ResizeEdge::TopRight => XdgResizeEdge::TopRight,
                ResizeEdge::BottomLeft => XdgResizeEdge::BottomLeft,
                ResizeEdge::BottomRight => XdgResizeEdge::BottomRight,
            };
            win.toplevel.resize(seat, self.state.last_input_serial, xdg_edge);
        }
    }

    pub fn set_cursor_style(&mut self, style: CursorStyle) {
        if self.state.cursor_style == style && !self.state.cursor_hidden {
            return;
        }
        self.state.cursor_style = style;
        if !self.state.cursor_hidden {
            self.state.apply_cursor(&self.conn);
        }
    }

    pub fn hide_cursor(&mut self) {
        if !self.state.cursor_hidden {
            self.state.cursor_hidden = true;
            if self.state.ptr_focus.is_some()
                && let Some(ptr) = self.state.pointer.as_ref()
            {
                ptr.set_cursor(self.state.ptr_enter_serial, None, 0, 0);
            }
        }
    }

    pub fn show_cursor(&mut self) {
        if self.state.cursor_hidden {
            self.state.cursor_hidden = false;
            self.state.apply_cursor(&self.conn);
        }
    }

    pub fn set_ime_cursor_rect(&self, x: i32, y: i32, w: i32, h: i32) {
        if let Some(ti) = self.state.text_input.as_ref()
            && self.state.ime_window.is_some()
        {
            ti.set_cursor_rectangle(x, y, w.max(1), h.max(1));
            ti.commit();
        }
    }

    pub fn write_clipboard(&mut self, text: String) {
        self.state.clipboard_text = text;
        if let (Some(mgr), Some(dev)) = (self.state.data_mgr.as_ref(), self.state.data_device.as_ref()) {
            let source = mgr.create_data_source(&self.qh, ());
            source.offer("text/plain;charset=utf-8".into());
            source.offer("text/plain".into());
            source.offer("UTF8_STRING".into());
            dev.set_selection(Some(&source), self.state.last_input_serial);
            self.state.clipboard_source = Some(source);
            let _ = self.conn.flush();
        }
    }

    pub fn read_clipboard(&mut self) -> Option<String> {
        if self.state.clipboard_source.is_some() {
            return Some(self.state.clipboard_text.clone());
        }
        let offer = self.state.clipboard_offer.clone()?;
        let mime = pick_text_mime(self.state.offer_mimes.get(&offer.id())?)?;
        let (r, w) = make_pipe().ok()?;
        offer.receive(mime.to_string(), w.as_fd());
        drop(w);
        let _ = self.conn.flush();
        read_fd_timeout(r, Duration::from_millis(200))
    }

    pub fn write_primary(&mut self, text: String) {
        self.state.primary_text = text;
        if let (Some(mgr), Some(dev)) = (self.state.primary_mgr.as_ref(), self.state.primary_device.as_ref()) {
            let source = mgr.create_source(&self.qh, ());
            source.offer("text/plain;charset=utf-8".into());
            source.offer("text/plain".into());
            source.offer("UTF8_STRING".into());
            dev.set_selection(Some(&source), self.state.last_input_serial);
            self.state.primary_source = Some(source);
            let _ = self.conn.flush();
        }
    }

    pub fn read_primary(&mut self) -> Option<String> {
        if self.state.primary_source.is_some() {
            return Some(self.state.primary_text.clone());
        }
        let offer = self.state.primary_offer.clone()?;
        let mime = pick_text_mime(self.state.primary_mimes.get(&offer.id())?)?;
        let (r, w) = make_pipe().ok()?;
        offer.receive(mime.to_string(), w.as_fd());
        drop(w);
        let _ = self.conn.flush();
        read_fd_timeout(r, Duration::from_millis(200))
    }

    pub fn refresh_interval(&self, id: WindowId) -> Option<Duration> {
        let us = self.state.windows.get(&id).map(|w| w.output_refresh_us).unwrap_or_else(|| self.default_refresh_us());
        (us > 0).then(|| Duration::from_micros(us))
    }

    pub fn default_refresh_us(&self) -> u64 {
        let mhz = self.state.outputs.values().map(|o| o.refresh_mhz).max().unwrap_or(60_000).max(1_000);
        (1_000_000_000u64) / u64::from(mhz)
    }

    pub fn flush(&self) {
        let _ = self.conn.flush();
    }

    /// Reads pending Wayland socket messages non-blockingly and dispatches them into `out`.
    pub fn dispatch(&mut self, out: &mut Vec<PlatformEvent>) -> Result<(), String> {
        let _ = self.queue.dispatch_pending(&mut self.state);
        if let Some(guard) = self.conn.prepare_read() {
            match guard.read() {
                Ok(_) => {},
                Err(wayland_client::backend::WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {},
                Err(e) => return Err(format!("Wayland read error: {e}")),
            }
        }
        self.queue.dispatch_pending(&mut self.state).map_err(|e| format!("Wayland dispatch error: {e}"))?;
        // Emit any due keyboard repeat ticks.
        let now = Instant::now();
        if let Some(mut rep) = self.state.repeat_key.take() {
            if now >= rep.next_at {
                if let Some(win) = self.state.kbd_focus {
                    self.state.events.push(PlatformEvent::KeyDown {
                        window: win,
                        stroke: rep.stroke.clone(),
                        text: rep.text.clone(),
                        repeat: true,
                    });
                }
                rep.next_at = now + self.state.repeat_interval;
            }
            self.state.repeat_key = Some(rep);
        }
        out.append(&mut self.state.events);
        Ok(())
    }

    /// Next deadline needed by keyboard repeat, if a repeatable key is currently held.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.state.repeat_key.as_ref().map(|r| r.next_at)
    }

    pub fn modifiers(&self) -> Modifiers {
        self.state.modifiers
    }
}

struct OutputInfo {
    #[allow(dead_code)]
    output: WlOutput,
    scale: i32,
    refresh_mhz: u32,
}

struct WlWindow {
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
    decoration: Option<ZxdgToplevelDecorationV1>,
    fractional: Option<WpFractionalScaleV1>,
    viewport: Option<WpViewport>,
    blur: Option<OrgKdeKwinBlur>,
    frame_cb: Option<WlCallback>,
    width: u32,
    height: u32,
    pending_w: u32,
    pending_h: u32,
    scale: f32,
    has_fractional: bool,
    configured: bool,
    maximized: bool,
    fullscreen: bool,
    activated: bool,
    tiling: Tiling,
    server_deco: bool,
    pending_max: bool,
    pending_full: bool,
    pending_act: bool,
    pending_tiling: Tiling,
    output_refresh_us: u64,
}

struct RepeatKey {
    keycode: u32,
    stroke: Keystroke,
    text: Option<String>,
    next_at: Instant,
}

struct LastClick {
    at: Instant,
    button: MouseButton,
    x: f32,
    y: f32,
    count: u8,
}

struct WlState {
    compositor: WlCompositor,
    wm_base: XdgWmBase,
    shm: Option<WlShm>,
    seat: Option<WlSeat>,
    deco_mgr: Option<ZxdgDecorationManagerV1>,
    frac_mgr: Option<WpFractionalScaleManagerV1>,
    viewporter: Option<WpViewporter>,
    data_mgr: Option<WlDataDeviceManager>,
    data_device: Option<WlDataDevice>,
    primary_mgr: Option<ZwpPrimarySelectionDeviceManagerV1>,
    primary_device: Option<ZwpPrimarySelectionDeviceV1>,
    activation: Option<XdgActivationV1>,
    blur_mgr: Option<OrgKdeKwinBlurManager>,
    text_input: Option<ZwpTextInputV3>,
    cursor_shape_mgr: Option<WpCursorShapeManagerV1>,
    cursor_shape_device: Option<WpCursorShapeDeviceV1>,
    keyboard: Option<WlKeyboard>,
    pointer: Option<WlPointer>,
    outputs: HashMap<u32, OutputInfo>,
    windows: HashMap<WindowId, WlWindow>,
    surface_to_win: HashMap<ObjectId, WindowId>,
    events: Vec<PlatformEvent>,
    xkb_ctx: xkb::Context,
    xkb_keymap: Option<xkb::Keymap>,
    xkb_state: Option<xkb::State>,
    xkb_compose: Option<xkb::compose::State>,
    modifiers: Modifiers,
    kbd_focus: Option<WindowId>,
    ptr_focus: Option<WindowId>,
    ptr_pos: (f32, f32),
    ptr_enter_serial: u32,
    last_input_serial: u32,
    last_click: Option<LastClick>,
    repeat_delay: Duration,
    repeat_interval: Duration,
    repeat_key: Option<RepeatKey>,
    axis_accum: (f32, f32),
    axis_discrete: (f32, f32),
    axis_v120: (i32, i32),
    cursor_surface: Option<WlSurface>,
    cursor_theme: Option<CursorTheme>,
    cursor_scale: u32,
    cursor_style: CursorStyle,
    cursor_hidden: bool,
    clipboard_text: String,
    clipboard_source: Option<WlDataSource>,
    clipboard_offer: Option<WlDataOffer>,
    primary_text: String,
    primary_source: Option<ZwpPrimarySelectionSourceV1>,
    primary_offer: Option<ZwpPrimarySelectionOfferV1>,
    offer_mimes: HashMap<ObjectId, Vec<String>>,
    primary_mimes: HashMap<ObjectId, Vec<String>>,
    dnd_offer: Option<WlDataOffer>,
    dnd_window: Option<WindowId>,
    ime_preedit: Option<String>,
    ime_commit: Option<String>,
    ime_window: Option<WindowId>,
    pending_activation: Option<String>,
}

impl WlState {
    fn apply_cursor(&mut self, conn: &Connection) {
        if self.ptr_focus.is_none() {
            return;
        }
        if let Some(dev) = self.cursor_shape_device.as_ref() {
            let shape = match self.cursor_style {
                CursorStyle::Arrow => CursorShape::Default,
                CursorStyle::IBeam => CursorShape::Text,
                CursorStyle::PointingHand => CursorShape::Pointer,
                CursorStyle::ResizeColumn => CursorShape::ColResize,
                CursorStyle::ResizeRow => CursorShape::RowResize,
                CursorStyle::ResizeUp => CursorShape::NResize,
                CursorStyle::ResizeDown => CursorShape::SResize,
                CursorStyle::ResizeLeft => CursorShape::WResize,
                CursorStyle::ResizeRight => CursorShape::EResize,
                CursorStyle::ResizeUpLeftDownRight => CursorShape::NwseResize,
                CursorStyle::ResizeUpRightDownLeft => CursorShape::NeswResize,
                CursorStyle::ClosedHand => CursorShape::Grabbing,
            };
            dev.set_shape(self.ptr_enter_serial, shape);
            return;
        }
        let (Some(ptr), Some(surf), Some(shm)) =
            (self.pointer.as_ref(), self.cursor_surface.as_ref(), self.shm.as_ref())
        else {
            return;
        };
        let scale =
            self.ptr_focus.and_then(|id| self.windows.get(&id)).map(|w| w.scale.round().max(1.0) as u32).unwrap_or(1);
        if self.cursor_theme.is_none() || self.cursor_scale != scale {
            let size = std::env::var("XCURSOR_SIZE").ok().and_then(|s| s.parse::<u32>().ok()).unwrap_or(24);
            let name = std::env::var("XCURSOR_THEME").ok();
            self.cursor_theme =
                CursorTheme::load_from_name(conn, shm.clone(), name.as_deref().unwrap_or("default"), size * scale).ok();
            self.cursor_scale = scale;
        }
        let Some(theme) = self.cursor_theme.as_mut() else { return };
        let names: &[&str] = match self.cursor_style {
            CursorStyle::Arrow => &["default", "left_ptr"],
            CursorStyle::IBeam => &["text", "xterm", "ibeam"],
            CursorStyle::PointingHand => &["pointer", "hand2", "hand1"],
            CursorStyle::ResizeColumn => &["col-resize", "ew-resize", "sb_h_double_arrow"],
            CursorStyle::ResizeRow => &["row-resize", "ns-resize", "sb_v_double_arrow"],
            CursorStyle::ResizeUp => &["n-resize", "top_side"],
            CursorStyle::ResizeDown => &["s-resize", "bottom_side"],
            CursorStyle::ResizeLeft => &["w-resize", "left_side"],
            CursorStyle::ResizeRight => &["e-resize", "right_side"],
            CursorStyle::ResizeUpLeftDownRight => &["nwse-resize", "top_left_corner"],
            CursorStyle::ResizeUpRightDownLeft => &["nesw-resize", "top_right_corner"],
            CursorStyle::ClosedHand => &["grabbing", "fleur", "closedhand"],
        };
        for &n in names {
            if let Some(cursor) = theme.get_cursor(n) {
                let img = &cursor[0];
                let (w, h) = img.dimensions();
                let (hx, hy) = img.hotspot();
                surf.set_buffer_scale(scale as i32);
                surf.attach(Some(img), 0, 0);
                surf.damage_buffer(0, 0, w as i32, h as i32);
                surf.commit();
                ptr.set_cursor(self.ptr_enter_serial, Some(surf), (hx / scale) as i32, (hy / scale) as i32);
                break;
            }
        }
    }

    fn sync_modifiers(&mut self) {
        let Some(st) = self.xkb_state.as_ref() else { return };
        let eff = xkb::STATE_MODS_EFFECTIVE;
        let next = Modifiers {
            control: st.mod_name_is_active(xkb::MOD_NAME_CTRL, eff),
            alt: st.mod_name_is_active(xkb::MOD_NAME_ALT, eff),
            shift: st.mod_name_is_active(xkb::MOD_NAME_SHIFT, eff),
            platform: st.mod_name_is_active(xkb::MOD_NAME_LOGO, eff),
            function: false,
        };
        if next != self.modifiers {
            self.modifiers = next;
            if let Some(win) = self.kbd_focus {
                self.events.push(PlatformEvent::ModifiersChanged { window: win, modifiers: next });
            }
        }
    }

    fn flush_axis(&mut self) {
        let Some(window) = self.ptr_focus else {
            self.axis_accum = (0.0, 0.0);
            self.axis_discrete = (0.0, 0.0);
            self.axis_v120 = (0, 0);
            return;
        };
        if self.axis_v120 != (0, 0) {
            let dx = self.axis_v120.0 as f32 / 120.0 * 3.0;
            let dy = self.axis_v120.1 as f32 / 120.0 * 3.0;
            self.events.push(PlatformEvent::PointerScroll { window, dx, dy, lines: true });
        } else if self.axis_discrete != (0.0, 0.0) {
            self.events.push(PlatformEvent::PointerScroll {
                window,
                dx: self.axis_discrete.0 * 3.0,
                dy: self.axis_discrete.1 * 3.0,
                lines: true,
            });
        } else if self.axis_accum != (0.0, 0.0) {
            self.events.push(PlatformEvent::PointerScroll {
                window,
                dx: self.axis_accum.0,
                dy: self.axis_accum.1,
                lines: false,
            });
        }
        self.axis_accum = (0.0, 0.0);
        self.axis_discrete = (0.0, 0.0);
        self.axis_v120 = (0, 0);
    }

    fn init_compose(&mut self) {
        let locale = std::env::var_os("LC_ALL")
            .or_else(|| std::env::var_os("LC_CTYPE"))
            .or_else(|| std::env::var_os("LANG"))
            .unwrap_or_else(|| OsString::from("C.UTF-8"));
        if let Ok(table) = xkb::compose::Table::new_from_locale(&self.xkb_ctx, &locale, xkb::compose::COMPILE_NO_FLAGS)
        {
            self.xkb_compose = Some(xkb::compose::State::new(&table, xkb::compose::STATE_NO_FLAGS));
        }
    }
}

delegate_noop!(WlState: ignore WlCompositor);
delegate_noop!(WlState: ignore WlShm);
delegate_noop!(WlState: ignore WlDataDeviceManager);
delegate_noop!(WlState: ignore ZxdgDecorationManagerV1);
delegate_noop!(WlState: ignore WpFractionalScaleManagerV1);
delegate_noop!(WlState: ignore WpViewporter);
delegate_noop!(WlState: ignore WpViewport);
delegate_noop!(WlState: ignore ZwpPrimarySelectionDeviceManagerV1);
delegate_noop!(WlState: ignore XdgActivationV1);
delegate_noop!(WlState: ignore OrgKdeKwinBlurManager);
delegate_noop!(WlState: ignore OrgKdeKwinBlur);
delegate_noop!(WlState: ignore ZwpTextInputManagerV3);
delegate_noop!(WlState: ignore WpCursorShapeManagerV1);
delegate_noop!(WlState: ignore WpCursorShapeDeviceV1);
delegate_noop!(WlState: ignore wayland_client::protocol::wl_region::WlRegion);

impl Dispatch<WlRegistry, GlobalListContents> for WlState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } if interface == "wl_output" => {
                let out: WlOutput = registry.bind(name, version.min(4), qh, name);
                state.outputs.insert(name, OutputInfo { output: out, scale: 1, refresh_mhz: 60_000 });
            },
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs.remove(&name);
            },
            _ => {},
        }
    }
}

impl Dispatch<WlOutput, u32> for WlState {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        &name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.outputs.get_mut(&name) else { return };
        match event {
            wl_output::Event::Mode { flags, refresh, .. } => {
                if let WEnum::Value(f) = flags
                    && f.contains(wl_output::Mode::Current)
                    && refresh > 0
                {
                    info.refresh_mhz = refresh as u32;
                    let us = 1_000_000_000u64 / u64::from(info.refresh_mhz);
                    for win in state.windows.values_mut() {
                        win.output_refresh_us = us;
                    }
                }
            },
            wl_output::Event::Scale { factor } if factor > 0 => {
                info.scale = factor;
            },
            _ => {},
        }
    }
}

impl Dispatch<WlSurface, ()> for WlState {
    fn event(
        state: &mut Self,
        surface: &WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(&id) = state.surface_to_win.get(&surface.id()) else { return };
        match event {
            wl_surface::Event::PreferredBufferScale { factor } if factor > 0 => {
                if let Some(win) = state.windows.get_mut(&id)
                    && !win.has_fractional
                    && (win.scale - factor as f32).abs() > 0.001
                {
                    win.scale = factor as f32;
                    if win.configured {
                        state.events.push(configure_event(id, win));
                    }
                }
            },
            wl_surface::Event::Enter { output } => {
                if let Some(info) = state.outputs.values().find(|o| o.output.id() == output.id())
                    && let Some(win) = state.windows.get_mut(&id)
                {
                    win.output_refresh_us = 1_000_000_000u64 / u64::from(info.refresh_mhz.max(1_000));
                    if !win.has_fractional && (win.scale - info.scale as f32).abs() > 0.001 {
                        win.scale = info.scale as f32;
                        if win.configured {
                            state.events.push(configure_event(id, win));
                        }
                    }
                }
            },
            _ => {},
        }
    }
}

impl Dispatch<WpFractionalScaleV1, WindowId> for WlState {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        &id: &WindowId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && scale > 0
            && let Some(win) = state.windows.get_mut(&id)
        {
            win.has_fractional = true;
            let next = scale as f32 / 120.0;
            if (win.scale - next).abs() > 0.001 {
                win.scale = next;
                if win.configured {
                    state.events.push(configure_event(id, win));
                }
            }
        }
    }
}

impl Dispatch<XdgWmBase, ()> for WlState {
    fn event(_: &mut Self, wm: &XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, WindowId> for WlState {
    fn event(
        state: &mut Self,
        xdg: &XdgSurface,
        event: xdg_surface::Event,
        &id: &WindowId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
            if let Some(win) = state.windows.get_mut(&id) {
                win.width = win.pending_w.max(1);
                win.height = win.pending_h.max(1);
                win.maximized = win.pending_max;
                win.fullscreen = win.pending_full;
                win.activated = win.pending_act;
                win.tiling = win.pending_tiling;
                win.configured = true;
                state.events.push(configure_event(id, win));
            }
        }
    }
}

impl Dispatch<XdgToplevel, WindowId> for WlState {
    fn event(
        state: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        &id: &WindowId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(win) = state.windows.get_mut(&id) else { return };
        match event {
            xdg_toplevel::Event::Configure { width, height, states } => {
                if width > 0 {
                    win.pending_w = width as u32;
                }
                if height > 0 {
                    win.pending_h = height as u32;
                }
                let mut max = false;
                let mut full = false;
                let mut act = false;
                let mut tiling = Tiling::default();
                for chunk in states.as_chunks::<4>().0 {
                    let v = u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                    match XdgState::try_from(v) {
                        Ok(XdgState::Maximized) => max = true,
                        Ok(XdgState::Fullscreen) => full = true,
                        Ok(XdgState::Activated) => act = true,
                        Ok(XdgState::TiledLeft) => tiling.left = true,
                        Ok(XdgState::TiledRight) => tiling.right = true,
                        Ok(XdgState::TiledTop) => tiling.top = true,
                        Ok(XdgState::TiledBottom) => tiling.bottom = true,
                        _ => {},
                    }
                }
                win.pending_max = max;
                win.pending_full = full;
                win.pending_act = act;
                win.pending_tiling = tiling;
            },
            xdg_toplevel::Event::Close => state.events.push(PlatformEvent::CloseRequested(id)),
            _ => {},
        }
    }
}

impl Dispatch<ZxdgToplevelDecorationV1, WindowId> for WlState {
    fn event(
        state: &mut Self,
        _: &ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        &id: &WindowId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event
            && let Some(win) = state.windows.get_mut(&id)
        {
            win.server_deco = mode == WEnum::Value(DecoMode::ServerSide);
            if win.configured {
                state.events.push(configure_event(id, win));
            }
        }
    }
}

impl Dispatch<WlCallback, WindowId> for WlState {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        &id: &WindowId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event
            && let Some(win) = state.windows.get_mut(&id)
        {
            win.frame_cb = None;
            state.events.push(PlatformEvent::FrameReady { window: id, at: Instant::now() });
        }
    }
}

impl Dispatch<WlSeat, ()> for WlState {
    fn event(state: &mut Self, seat: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event {
            if caps.contains(Capability::Keyboard) && state.keyboard.is_none() {
                state.keyboard = Some(seat.get_keyboard(qh, ()));
            } else if !caps.contains(Capability::Keyboard)
                && let Some(k) = state.keyboard.take()
            {
                k.release();
            }
            if caps.contains(Capability::Pointer) && state.pointer.is_none() {
                let ptr = seat.get_pointer(qh, ());
                state.cursor_shape_device = state.cursor_shape_mgr.as_ref().map(|m| m.get_pointer(&ptr, qh, ()));
                state.pointer = Some(ptr);
            } else if !caps.contains(Capability::Pointer)
                && let Some(p) = state.pointer.take()
            {
                if let Some(dev) = state.cursor_shape_device.take() {
                    dev.destroy();
                }
                p.release();
            }
        }
    }
}

impl Dispatch<WlKeyboard, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Keymap { format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1), fd, size } => {
                // SAFETY: compositor provides a readable memfd/file of `size` bytes containing a NUL-terminated XKB keymap.
                let map = unsafe {
                    xkb::Keymap::new_from_fd(
                        &state.xkb_ctx,
                        fd,
                        size as usize,
                        xkb::KEYMAP_FORMAT_TEXT_V1,
                        xkb::KEYMAP_COMPILE_NO_FLAGS,
                    )
                };
                if let Ok(Some(km)) = map {
                    state.xkb_state = Some(xkb::State::new(&km));
                    state.xkb_keymap = Some(km);
                    state.init_compose();
                }
            },
            wl_keyboard::Event::Enter { surface, serial, .. } => {
                state.last_input_serial = serial;
                state.kbd_focus = state.surface_to_win.get(&surface.id()).copied();
                state.repeat_key = None;
            },
            wl_keyboard::Event::Leave { serial, .. } => {
                state.last_input_serial = serial;
                state.kbd_focus = None;
                state.repeat_key = None;
            },
            wl_keyboard::Event::Modifiers { mods_depressed, mods_latched, mods_locked, group, .. } => {
                if let Some(st) = state.xkb_state.as_mut() {
                    st.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
                }
                state.sync_modifiers();
            },
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                state.repeat_delay = Duration::from_millis(delay.max(0) as u64);
                state.repeat_interval =
                    if rate > 0 { Duration::from_micros(1_000_000 / rate as u64) } else { Duration::from_secs(3600) };
            },
            wl_keyboard::Event::Key { serial, key, state: WEnum::Value(ks), .. } => {
                state.last_input_serial = serial;
                let Some(window) = state.kbd_focus else { return };
                let xkb_code = xkb::Keycode::new(key + 8);
                let Some((sym, raw_sym, utf8, repeats)) = ({
                    let st = state.xkb_state.as_ref();
                    let km = state.xkb_keymap.as_ref();
                    st.zip(km).map(|(st, km)| {
                        let sym = st.key_get_one_sym(xkb_code);
                        let layout = st.key_get_layout(xkb_code);
                        let raw_sym = km.key_get_syms_by_level(xkb_code, layout, 0).first().copied().unwrap_or(sym);
                        let utf8 = st.key_get_utf8(xkb_code);
                        let repeats = km.key_repeats(xkb_code);
                        (sym, raw_sym, utf8, repeats)
                    })
                }) else {
                    return;
                };

                if ks == KeyState::Released {
                    if state.repeat_key.as_ref().is_some_and(|r| r.keycode == key) {
                        state.repeat_key = None;
                    }
                    if let Some(name) = keysym_to_name(raw_sym, sym) {
                        let stroke = Keystroke { modifiers: state.modifiers, key: name, key_char: None };
                        state.events.push(PlatformEvent::KeyUp { window, stroke });
                    }
                    return;
                }

                // Feed dead-key compose table on press.
                let mut text =
                    if !utf8.is_empty() && !utf8.chars().all(|c| c.is_control()) { Some(utf8) } else { None };
                if let Some(comp) = state.xkb_compose.as_mut() {
                    comp.feed(sym);
                    match comp.status() {
                        xkb::compose::Status::Composing => {
                            return;
                        },
                        xkb::compose::Status::Composed => {
                            if let Some(s) = comp.utf8()
                                && !s.is_empty()
                            {
                                text = Some(s);
                            }
                            comp.reset();
                        },
                        xkb::compose::Status::Cancelled => {
                            comp.reset();
                            return;
                        },
                        xkb::compose::Status::Nothing => {},
                    }
                }

                let Some(name) = keysym_to_name(raw_sym, sym) else {
                    if let Some(t) = text {
                        state.events.push(PlatformEvent::ImeCommit { window, text: t });
                    }
                    return;
                };
                let stroke = Keystroke { modifiers: state.modifiers, key: name, key_char: text.clone() };
                if repeats && state.repeat_interval < Duration::from_secs(10) {
                    state.repeat_key = Some(RepeatKey {
                        keycode: key,
                        stroke: stroke.clone(),
                        text: text.clone(),
                        next_at: Instant::now() + state.repeat_delay,
                    });
                } else {
                    state.repeat_key = None;
                }
                state.events.push(PlatformEvent::KeyDown { window, stroke, text, repeat: false });
            },
            _ => {},
        }
    }
}

impl Dispatch<WlPointer, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter { serial, surface, surface_x, surface_y } => {
                state.ptr_enter_serial = serial;
                state.ptr_focus = state.surface_to_win.get(&surface.id()).copied();
                state.ptr_pos = (surface_x as f32, surface_y as f32);
                if !state.cursor_hidden {
                    state.apply_cursor(conn);
                }
                if let Some(window) = state.ptr_focus {
                    state.events.push(PlatformEvent::PointerMove { window, x: state.ptr_pos.0, y: state.ptr_pos.1 });
                }
            },
            wl_pointer::Event::Leave { serial, .. } => {
                state.ptr_enter_serial = serial;
                if let Some(window) = state.ptr_focus.take() {
                    state.events.push(PlatformEvent::PointerLeave(window));
                }
            },
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                state.ptr_pos = (surface_x as f32, surface_y as f32);
                if state.cursor_hidden {
                    state.cursor_hidden = false;
                    state.apply_cursor(conn);
                }
                if let Some(window) = state.ptr_focus {
                    state.events.push(PlatformEvent::PointerMove { window, x: state.ptr_pos.0, y: state.ptr_pos.1 });
                }
            },
            wl_pointer::Event::Button { serial, button, state: WEnum::Value(bs), .. } => {
                state.last_input_serial = serial;
                let Some(window) = state.ptr_focus else { return };
                let btn = match button {
                    0x110 => MouseButton::Left,
                    0x111 => MouseButton::Right,
                    0x112 => MouseButton::Middle,
                    other => MouseButton::Other(other),
                };
                let pressed = bs == ButtonState::Pressed;
                let (x, y) = state.ptr_pos;
                let click_count = if pressed {
                    let now = Instant::now();
                    let next = match state.last_click {
                        Some(ref prev)
                            if prev.button == btn
                                && now.duration_since(prev.at) <= Duration::from_millis(400)
                                && (prev.x - x).hypot(prev.y - y) <= 6.0 =>
                        {
                            (prev.count % 3) + 1
                        },
                        _ => 1,
                    };
                    state.last_click = Some(LastClick { at: now, button: btn, x, y, count: next });
                    next
                } else {
                    state.last_click.as_ref().map_or(1, |c| c.count)
                };
                state.events.push(PlatformEvent::PointerButton { window, button: btn, pressed, x, y, click_count });
            },
            wl_pointer::Event::Axis { axis: WEnum::Value(axis), value, .. } => match axis {
                WlAxis::VerticalScroll => state.axis_accum.1 += value as f32,
                WlAxis::HorizontalScroll => state.axis_accum.0 += value as f32,
                _ => {},
            },
            wl_pointer::Event::AxisDiscrete { axis: WEnum::Value(axis), discrete } => match axis {
                WlAxis::VerticalScroll => state.axis_discrete.1 += discrete as f32,
                WlAxis::HorizontalScroll => state.axis_discrete.0 += discrete as f32,
                _ => {},
            },
            wl_pointer::Event::AxisValue120 { axis: WEnum::Value(axis), value120 } => match axis {
                WlAxis::VerticalScroll => state.axis_v120.1 += value120,
                WlAxis::HorizontalScroll => state.axis_v120.0 += value120,
                _ => {},
            },
            wl_pointer::Event::Frame => state.flush_axis(),
            _ => {},
        }
    }
}

impl Dispatch<WlDataDevice, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        conn: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                state.offer_mimes.insert(id.id(), Vec::new());
            },
            wl_data_device::Event::Selection { id } => {
                if let Some(old) = state.clipboard_offer.take() {
                    state.offer_mimes.remove(&old.id());
                    old.destroy();
                }
                state.clipboard_offer = id;
            },
            wl_data_device::Event::Enter { serial, surface, id, .. } => {
                state.dnd_window = state.surface_to_win.get(&surface.id()).copied();
                if let Some(offer) = id {
                    let has_uri =
                        state.offer_mimes.get(&offer.id()).is_some_and(|m| m.iter().any(|t| t == "text/uri-list"));
                    offer.accept(serial, has_uri.then(|| "text/uri-list".to_string()));
                    state.dnd_offer = Some(offer);
                }
            },
            wl_data_device::Event::Leave => {
                if let Some(old) = state.dnd_offer.take() {
                    state.offer_mimes.remove(&old.id());
                    old.destroy();
                }
                state.dnd_window = None;
            },
            wl_data_device::Event::Drop => {
                if let (Some(offer), Some(window)) = (state.dnd_offer.take(), state.dnd_window.take()) {
                    if let Ok((r, w)) = make_pipe() {
                        offer.receive("text/uri-list".to_string(), w.as_fd());
                        drop(w);
                        let _ = conn.flush();
                        if let Some(text) = read_fd_timeout(r, Duration::from_millis(200)) {
                            let paths = parse_uri_list(&text);
                            if !paths.is_empty() {
                                state.events.push(PlatformEvent::DropFiles { window, paths });
                            }
                        }
                    }
                    offer.finish();
                    state.offer_mimes.remove(&offer.id());
                    offer.destroy();
                }
            },
            _ => {},
        }
    }

    wayland_client::event_created_child!(WlState, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<WlDataOffer, ()> for WlState {
    fn event(
        state: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            state.offer_mimes.entry(offer.id()).or_default().push(mime_type);
        }
    }
}

impl Dispatch<WlDataSource, ()> for WlState {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                let mut f = std::fs::File::from(fd);
                let _ = f.write_all(state.clipboard_text.as_bytes());
            },
            wl_data_source::Event::Cancelled => {
                if state.clipboard_source.as_ref().is_some_and(|s| s.id() == source.id()) {
                    state.clipboard_source = None;
                }
                source.destroy();
            },
            _ => {},
        }
    }
}

impl Dispatch<ZwpPrimarySelectionDeviceV1, ()> for WlState {
    fn event(
        state: &mut Self,
        _: &ZwpPrimarySelectionDeviceV1,
        event: zwp_primary_selection_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_primary_selection_device_v1::Event::DataOffer { offer } => {
                state.primary_mimes.insert(offer.id(), Vec::new());
            },
            zwp_primary_selection_device_v1::Event::Selection { id } => {
                if let Some(old) = state.primary_offer.take() {
                    state.primary_mimes.remove(&old.id());
                    old.destroy();
                }
                state.primary_offer = id;
            },
            _ => {},
        }
    }

    wayland_client::event_created_child!(WlState, ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (ZwpPrimarySelectionOfferV1, ()),
    ]);
}

impl Dispatch<ZwpPrimarySelectionOfferV1, ()> for WlState {
    fn event(
        state: &mut Self,
        offer: &ZwpPrimarySelectionOfferV1,
        event: zwp_primary_selection_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_offer_v1::Event::Offer { mime_type } = event {
            state.primary_mimes.entry(offer.id()).or_default().push(mime_type);
        }
    }
}

impl Dispatch<ZwpPrimarySelectionSourceV1, ()> for WlState {
    fn event(
        state: &mut Self,
        source: &ZwpPrimarySelectionSourceV1,
        event: zwp_primary_selection_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_primary_selection_source_v1::Event::Send { fd, .. } => {
                let mut f = std::fs::File::from(fd);
                let _ = f.write_all(state.primary_text.as_bytes());
            },
            zwp_primary_selection_source_v1::Event::Cancelled => {
                if state.primary_source.as_ref().is_some_and(|s| s.id() == source.id()) {
                    state.primary_source = None;
                }
                source.destroy();
            },
            _ => {},
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for WlState {
    fn event(
        state: &mut Self,
        ti: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_text_input_v3::Event::Enter { surface } => {
                state.ime_window = state.surface_to_win.get(&surface.id()).copied();
                ti.enable();
                ti.commit();
            },
            zwp_text_input_v3::Event::Leave { .. } => {
                if let Some(window) = state.ime_window.take() {
                    state.events.push(PlatformEvent::ImePreedit { window, text: None });
                }
                state.ime_preedit = None;
                state.ime_commit = None;
                ti.disable();
                ti.commit();
            },
            zwp_text_input_v3::Event::PreeditString { text, .. } => {
                state.ime_preedit = text.filter(|s| !s.is_empty());
            },
            zwp_text_input_v3::Event::CommitString { text } => {
                state.ime_commit = text.filter(|s| !s.is_empty());
            },
            zwp_text_input_v3::Event::Done { .. } => {
                if let Some(window) = state.ime_window {
                    if let Some(commit) = state.ime_commit.take() {
                        state.events.push(PlatformEvent::ImeCommit { window, text: commit });
                    }
                    let pre = state.ime_preedit.take();
                    state.events.push(PlatformEvent::ImePreedit { window, text: pre });
                }
            },
            _ => {},
        }
    }
}

fn configure_event(id: WindowId, win: &WlWindow) -> PlatformEvent {
    PlatformEvent::Configure {
        window: id,
        width: win.width,
        height: win.height,
        scale: win.scale,
        maximized: win.maximized,
        fullscreen: win.fullscreen,
        activated: win.activated,
        tiling: win.tiling,
        server_decorations: win.server_deco,
    }
}

fn keysym_to_name(base: xkb::Keysym, shifted: xkb::Keysym) -> Option<String> {
    use xkb::Keysym;
    let raw = base.raw();
    // Ignore bare modifier presses.
    if matches!(
        raw,
        0xffe1..=0xffee | 0xfe03 | 0xfe01..=0xfe0f
    ) {
        return None;
    }
    let special = match base {
        Keysym::Return | Keysym::KP_Enter => Some("enter"),
        Keysym::Tab | Keysym::ISO_Left_Tab | Keysym::KP_Tab => Some("tab"),
        Keysym::space | Keysym::KP_Space => Some("space"),
        Keysym::BackSpace => Some("backspace"),
        Keysym::Delete | Keysym::KP_Delete => Some("delete"),
        Keysym::Escape => Some("escape"),
        Keysym::Insert | Keysym::KP_Insert => Some("insert"),
        Keysym::Home | Keysym::KP_Home => Some("home"),
        Keysym::End | Keysym::KP_End => Some("end"),
        Keysym::Page_Up | Keysym::KP_Page_Up => Some("pageup"),
        Keysym::Page_Down | Keysym::KP_Page_Down => Some("pagedown"),
        Keysym::Up | Keysym::KP_Up => Some("up"),
        Keysym::Down | Keysym::KP_Down => Some("down"),
        Keysym::Left | Keysym::KP_Left => Some("left"),
        Keysym::Right | Keysym::KP_Right => Some("right"),
        Keysym::Menu => Some("menu"),
        Keysym::Print => Some("print"),
        Keysym::Pause => Some("pause"),
        Keysym::XF86_Back => Some("back"),
        Keysym::XF86_Forward => Some("forward"),
        _ => None,
    };
    if let Some(s) = special {
        return Some(s.to_string());
    }
    // F1..=F35 (`0xffbe..=0xffe0`)
    if (0xffbe..=0xffe0).contains(&raw) {
        return Some(format!("f{}", raw - 0xffbe + 1));
    }
    // Prefer unshifted ASCII symbol so `ctrl-shift-c` reports `key = "c"` with `shift = true`,
    // matching `Keystroke::parse("ctrl-shift-c")`.
    let ch = base.key_char().or_else(|| shifted.key_char())?;
    if ch.is_control() {
        return None;
    }
    Some(if ch.is_ascii_uppercase() { ch.to_ascii_lowercase().to_string() } else { ch.to_string() })
}

fn pick_text_mime(mimes: &[String]) -> Option<&str> {
    for wanted in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"] {
        if let Some(found) = mimes.iter().find(|m| m.eq_ignore_ascii_case(wanted)) {
            return Some(found.as_str());
        }
    }
    mimes.iter().find(|m| m.starts_with("text/plain")).map(String::as_str)
}

fn make_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1 as RawFd; 2];
    // SAFETY: standard Linux `pipe2` with CLOEXEC.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: both descriptors returned by `pipe2`.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn read_fd_timeout(fd: OwnedFd, timeout: Duration) -> Option<String> {
    let raw = fd.as_raw_fd();
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    let deadline = Instant::now() + timeout;
    let mut file = std::fs::File::from(fd);
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                if out.len() >= 16 << 20 {
                    break;
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                let left = deadline.checked_duration_since(Instant::now())?;
                let mut pfd = libc::pollfd { fd: raw, events: libc::POLLIN, revents: 0 };
                let ms = left.as_millis().min(i32::MAX as u128) as i32;
                let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
                if rc <= 0 {
                    break;
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8(out).ok()
}

fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut paths = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("file://")
            && let Some(slash) = rest.find('/')
            && let Some(decoded) = crate::links::percent_decode(&rest[slash..])
        {
            paths.push(PathBuf::from(std::ffi::OsStr::from_bytes(&decoded)));
        }
    }
    paths
}

#[allow(dead_code)]
fn _cstr_unused(_: &CStr) {}
