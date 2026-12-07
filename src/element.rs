//! Draws a terminal's grid.
//!
//! Static grid geometry is built inside [`GridView`], cached in [`GridCache`],
//! and painted inside flat [`Window::paint_layer`] batches so `gpui-fast`
//! retains and replays the scene across cursor blink and glide frames without
//! re-locking the terminal, re-shaping text, or touching the glyph atlas.
//! Printable ASCII cells outside ligatures resolve through a per-face glyph
//! table directly into [`Window::paint_glyph`].

use std::cell::{Cell as StdCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::{COUNT as COLOR_COUNT, Colors as Overrides};
use alacritty_terminal::term::search::Match;
use alacritty_terminal::vte::ansi::{CursorShape, Rgb as VteRgb};
use gpui::{
    App, BorderStyle, Bounds, BoxShadow, Context, Corners, CursorStyle, DispatchPhase, Element, ElementId,
    ElementInputHandler, Entity, FocusHandle, Font, FontFeatures, FontId, FontStyle, FontWeight, GlobalElementId,
    GlyphId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, IntoElement, LayoutId, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Position, Render, RenderImage, ScrollEvent, ShapedLine, Size, StrikethroughStyle,
    Style, TextAlign, TextRun, UnderlineStyle, Window, WindowTextSystem, fill, font, point, px, quad, relative, size,
    transparent_black, underline_y_offset,
};

use crate::blocks::{self, snap};
use crate::commands::{self, Status};
use crate::config::{Config, Rgb, Unfocused};
use crate::graphics;
use crate::palette::{self, PaletteLut};
use crate::terminal::{TermSize, Terminal};
use crate::view::TerminalView;

/// Where the grid is on screen: what turns a mouse position into a cell.
#[derive(Clone, Copy, Debug)]
pub struct Geometry {
    /// The pane.
    pub bounds: Bounds<Pixels>,
    /// The top left of the grid, which is inset from the pane's.
    pub origin: Point<Pixels>,
    pub cell: Size<Pixels>,
    pub cols: usize,
    pub rows: usize,
    /// The cursor's cell, while it is on screen.
    pub cursor: Option<Bounds<Pixels>>,
}

impl Geometry {
    /// The cell under `position` (clamped into the grid) and whether the
    /// position is in the cell's right half.
    pub fn cell_at(&self, position: Point<Pixels>) -> (usize, usize, bool) {
        let x = ((position.x - self.origin.x) / self.cell.width).max(0.);
        let y = ((position.y - self.origin.y) / self.cell.height).max(0.);
        let col = (x as usize).min(self.cols.saturating_sub(1));
        let row = (y as usize).min(self.rows.saturating_sub(1));
        (col, row, x.fract() >= 0.5)
    }
}

/// The mark of a command, beside its own lines: where the mouse is on it.
#[derive(Clone, Copy, Debug)]
pub struct MarkSpot {
    /// The command's number in the terminal's log.
    pub id: u32,
    /// The first of its lines on screen.
    pub row: usize,
    /// From the pane's edge to the grid, as tall as the command's lines.
    pub bounds: Bounds<Pixels>,
}

/// The font and the size of a cell, for a config and a pane's zoom.
#[derive(Clone)]
pub struct Metrics {
    /// The font plain text is drawn in.
    pub font: Font,
    /// How heavy bold text is.
    pub bold: FontWeight,
    pub font_size: Pixels,
    pub cell: Size<Pixels>,
}

impl Metrics {
    pub fn new(config: &Config, zoom: f32, window: &Window) -> Metrics {
        let text_system = window.text_system();
        let font_size = px(config.font.size * 4. / 3. * zoom);
        let mut font = font(crate::fonts::grid(&config.font.family, text_system));
        font.weight = FontWeight(f32::from(config.font.weight));
        if !config.font.ligatures {
            // the two ways a font joins letters: by their context, and as plain ligatures
            font.features = FontFeatures(Arc::new(vec![("calt".into(), 0), ("liga".into(), 0)]));
        }
        let font_id = text_system.resolve_font(&font);
        let width = text_system.advance(font_id, font_size, 'm').map(|s| s.width).unwrap_or(font_size * 0.6);
        // letter spacing widens the cell: each character stays at the left of its own
        let width = (width + px(config.font.letter_spacing)).max(px(1.));
        let ascent = f32::from(text_system.ascent(font_id, font_size));
        let descent = f32::from(text_system.descent(font_id, font_size));
        let height = px(((ascent + descent.abs()) * config.font.line_height).ceil().max(1.));
        let bold = FontWeight(f32::from(config.font.bold_weight));
        Metrics { font, bold, font_size, cell: size(width, height) }
    }

    /// The grid that fits into an area of this size.
    pub fn grid(&self, area: Size<Pixels>, config: &Config) -> TermSize {
        let pad = config.window.padding;
        TermSize {
            cols: (((area.width - px(pad.x) * 2.) / self.cell.width) as usize).max(2),
            rows: (((area.height - px(pad.y) * 2.) / self.cell.height) as usize).max(1),
            cell_width: self.cell.width.into(),
            cell_height: self.cell.height.into(),
        }
    }
}

/// The cursor on its way from one cell to another.
#[derive(Clone, Copy, Default)]
pub struct Motion {
    from: (f32, f32),
    to: (f32, f32),
    start: Option<Instant>,
    /// Whether the cursor was on screen the frame before: it glides from
    /// where it was, and appears where it is.
    shown: bool,
}

impl Motion {
    /// Where the cursor is `now`, on a glide that takes `glide`, and whether it still moves.
    fn at(&self, now: Instant, glide: Duration) -> ((f32, f32), bool) {
        let Some(start) = self.start else { return (self.to, false) };
        let t = now.duration_since(start).as_secs_f32() / glide.as_secs_f32().max(0.001);
        if t >= 1. {
            return (self.to, false);
        }
        // fast out of the old cell, soft into the new one
        let eased = 1. - (1. - t).powi(3);
        let lerp = |a: f32, b: f32| a + (b - a) * eased;
        ((lerp(self.from.0, self.to.0), lerp(self.from.1, self.to.1)), true)
    }

    /// Where the cursor is drawn now that it belongs at `target`, and
    /// whether it is still moving.
    fn toward(&mut self, target: (f32, f32), now: Instant, glide: Duration) -> ((f32, f32), bool) {
        if !self.shown {
            *self = Motion { from: target, to: target, start: None, shown: true };
        } else if self.to != target {
            let (here, _) = self.at(now, glide);
            *self = Motion { from: here, to: target, start: Some(now), shown: true };
        }
        self.at(now, glide)
    }
}

/// Printable ASCII range `0x21..=0x7E` (space `0x20` produces no painted glyph).
const ASCII_FIRST: u8 = 0x21;
const ASCII_COUNT: usize = (0x7e - 0x21) + 1;

#[derive(Clone, Copy, Default)]
enum AsciiSlot {
    #[default]
    Unknown,
    Direct {
        font_id: FontId,
        glyph_id: GlyphId,
        x: Pixels,
        y: Pixels,
    },
    Complex,
}

struct FontCache {
    key: (u64, u32, u32),
    metrics: Metrics,
    thickness: Pixels,
    faces: [Font; 4],
    underline_y: [Pixels; 4],
    strike_y: [Pixels; 4],
    ascii: [[AsciiSlot; ASCII_COUNT]; 4],
}

impl FontCache {
    fn new(config: &Config, zoom: f32, scale: f32, window: &Window) -> Self {
        let metrics = Metrics::new(config, zoom, window);
        let base = &metrics.font;
        let faces = [
            base.clone(),
            Font { weight: metrics.bold, ..base.clone() },
            Font { style: FontStyle::Italic, ..base.clone() },
            Font { weight: metrics.bold, style: FontStyle::Italic, ..base.clone() },
        ];
        let text_system = window.text_system();
        let mut underline_y = [px(0.); 4];
        let mut strike_y = [px(0.); 4];
        for (idx, face) in faces.iter().enumerate() {
            let id = text_system.resolve_font(face);
            let ascent = text_system.ascent(id, metrics.font_size);
            let descent = text_system.descent(id, metrics.font_size);
            let baseline_y = (metrics.cell.height - ascent - descent) / 2. + ascent;
            underline_y[idx] = underline_y_offset(metrics.cell.height, ascent, descent);
            strike_y[idx] = ((ascent * 0.5) + baseline_y) * 0.5;
        }
        let thickness = px((f32::from(metrics.font_size) / 14.).round().max(1.));
        Self {
            key: (config.generation(), zoom.to_bits(), scale.to_bits()),
            metrics,
            thickness,
            faces,
            underline_y,
            strike_y,
            ascii: [[AsciiSlot::Unknown; ASCII_COUNT]; 4],
        }
    }

    #[inline]
    fn ascii_glyph(&mut self, face_idx: usize, byte: u8, text_system: &WindowTextSystem) -> AsciiSlot {
        let slot_idx = usize::from(byte - ASCII_FIRST);
        let cached = self.ascii[face_idx][slot_idx];
        if !matches!(cached, AsciiSlot::Unknown) {
            return cached;
        }
        let buf = [byte];
        let text = std::str::from_utf8(&buf).unwrap();
        let run = TextRun {
            len: 1,
            font: self.faces[face_idx].clone(),
            color: gpui::black(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let layout = text_system.layout_line(text, self.metrics.font_size, &[run], Some(self.metrics.cell.width));
        let resolved =
            if layout.runs.len() == 1 && layout.runs[0].glyphs.len() == 1 && !layout.runs[0].glyphs[0].is_emoji {
                let shaped_run = &layout.runs[0];
                let glyph = &shaped_run.glyphs[0];
                let baseline_y = (self.metrics.cell.height - layout.ascent - layout.descent) / 2. + layout.ascent;
                AsciiSlot::Direct {
                    font_id: shaped_run.font_id,
                    glyph_id: glyph.id,
                    x: glyph.position.x,
                    y: baseline_y + glyph.position.y,
                }
            } else {
                AsciiSlot::Complex
            };
        self.ascii[face_idx][slot_idx] = resolved;
        resolved
    }
}

#[inline]
fn face_index(bold: bool, italic: bool) -> usize {
    usize::from(bold) | (usize::from(italic) << 1)
}

#[derive(Clone, Copy)]
struct CachedGlyph {
    origin: Point<Pixels>,
    font_id: FontId,
    glyph_id: GlyphId,
    color: Hsla,
    is_emoji: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct GridKey {
    term_gen: u64,
    config_gen: u64,
    zoom_bits: u32,
    scale_bits: u32,
    bounds_bits: [u32; 4],
    hovered_mark: Option<u32>,
    search_key: Option<(usize, usize, Option<usize>)>,
}

/// Persistent buffers and cached glyph lists for one terminal pane.
#[derive(Default)]
pub struct GridCache {
    fonts: Option<FontCache>,
    palette_config_gen: u64,
    palette_overrides: Option<Box<[Option<VteRgb>; COLOR_COUNT]>>,
    palette: PaletteLut,
    key: Option<GridKey>,
    origin: Point<Pixels>,
    cell: Size<Pixels>,
    font_size: Pixels,
    thickness: Pixels,
    ground: Option<Hsla>,
    behind: Option<Rgb>,
    ink: Hsla,
    cursor_color: Hsla,
    on_cursor: Hsla,
    pointer: CursorStyle,
    /// Raw visible cursor cell before unfocused-shape override: row, col, width, shape, char, flags.
    cursor: Option<(usize, usize, usize, CursorShape, char, Flags)>,
    lag_content: Option<u64>,
    /// Set when `GridElement::prepaint` actually rebuilt the grid so `lag::paint` includes its time.
    rebuilt_started: Option<Instant>,
    // Painted layers, reused across frames without freeing capacity.
    rects: Vec<(Bounds<Pixels>, Hsla)>,
    search_rects: Vec<(Bounds<Pixels>, Hsla)>,
    pills: Vec<(Bounds<Pixels>, Hsla)>,
    images: Vec<ImageLayout>,
    fills: Vec<(Bounds<Pixels>, Hsla)>,
    underlines: Vec<(Point<Pixels>, Pixels, UnderlineStyle)>,
    strikes: Vec<(Point<Pixels>, Pixels, StrikethroughStyle)>,
    glyphs: Vec<CachedGlyph>,
    // Scratch buffers reused during grid rebuilds.
    backgrounds: Vec<(usize, usize, usize, Hsla)>,
    found: Vec<(usize, usize, usize, Hsla)>,
    block_cells: Vec<(usize, usize, usize, blocks::Shape, Hsla)>,
    image_cells: Vec<(usize, usize, u32, usize, usize)>,
    pieces: Vec<(usize, usize, usize, usize, u32, usize, usize)>,
    blocks: Vec<(usize, usize, usize, usize, u32, usize, usize)>,
    block_index: HashMap<(usize, usize, u32, usize), usize>,
    marked: Vec<(u32, usize, usize)>,
    commands: Vec<(u32, usize, usize, Hsla)>,
    runs: Vec<Run>,
    run_text: String,
}

impl GridCache {
    fn ensure_fonts(&mut self, config: &Config, zoom: f32, scale: f32, window: &Window) -> &mut FontCache {
        let key = (config.generation(), zoom.to_bits(), scale.to_bits());
        let valid = self.fonts.as_ref().is_some_and(|cached| cached.key == key);
        if !valid {
            self.fonts = Some(FontCache::new(config, zoom, scale, window));
        }
        self.fonts.as_mut().unwrap()
    }

    fn ensure_palette(&mut self, config_gen: u64, overrides: &Overrides, colors: &crate::config::Colors) {
        let same_config = self.palette_config_gen == config_gen;
        let same_overrides =
            self.palette_overrides.as_ref().is_some_and(|prev| (0..COLOR_COUNT).all(|i| prev[i] == overrides[i]));
        if same_config && same_overrides {
            return;
        }
        let saved = self.palette_overrides.get_or_insert_with(|| Box::new([None; COLOR_COUNT]));
        for (i, slot) in saved.iter_mut().enumerate() {
            *slot = overrides[i];
        }
        self.palette_config_gen = config_gen;
        self.palette.rebuild(overrides, colors);
    }
}

/// Retained child view that paints only the terminal grid (not the blinking/gliding cursor).
/// Because cursor blink and glide do not notify this entity, `gpui-fast` replays its painted
/// scene directly via `Scene::replay` with zero terminal locks or glyph atlas lookups.
pub struct GridView {
    terminal: Entity<Terminal>,
    geometry: Rc<StdCell<Option<Geometry>>>,
    marks: Rc<RefCell<Vec<MarkSpot>>>,
    cache: Rc<RefCell<GridCache>>,
    pub zoom: f32,
    pub hovered_mark: Option<u32>,
    pub search: Option<(Rc<[Match]>, Option<usize>)>,
}

impl GridView {
    pub fn new(
        terminal: Entity<Terminal>,
        geometry: Rc<StdCell<Option<Geometry>>>,
        marks: Rc<RefCell<Vec<MarkSpot>>>,
        cache: Rc<RefCell<GridCache>>,
    ) -> Self {
        Self { terminal, geometry, marks, cache, zoom: 1., hovered_mark: None, search: None }
    }
}

impl Render for GridView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        GridElement {
            terminal: self.terminal.clone(),
            geometry: self.geometry.clone(),
            marks: self.marks.clone(),
            cache: self.cache.clone(),
            zoom: self.zoom,
            hovered_mark: self.hovered_mark,
            search: self.search.clone(),
        }
    }
}

struct GridElement {
    terminal: Entity<Terminal>,
    geometry: Rc<StdCell<Option<Geometry>>>,
    marks: Rc<RefCell<Vec<MarkSpot>>>,
    cache: Rc<RefCell<GridCache>>,
    zoom: f32,
    hovered_mark: Option<u32>,
    search: Option<(Rc<[Match]>, Option<usize>)>,
}

impl IntoElement for GridElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for GridElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let started = Instant::now();
        let scale = window.scale_factor();
        let (term_size, origin, cell, font_size, thickness, config_gen) = {
            let config = cx.global::<Config>();
            let mut cache = self.cache.borrow_mut();
            let font_cache = cache.ensure_fonts(config, self.zoom, scale, window);
            let cell = font_cache.metrics.cell;
            let font_size = font_cache.metrics.font_size;
            let thickness = font_cache.thickness;
            let term_size = font_cache.metrics.grid(bounds.size, config);
            let pad = config.window.padding;
            let (mut left, mut top) = (px(pad.x), px(pad.y));
            if config.window.dynamic_padding {
                // what is left beyond the last whole cell goes to both sides alike
                left += ((bounds.size.width - left * 2. - cell.width * term_size.cols as f32) / 2.).max(px(0.));
                top += ((bounds.size.height - top * 2. - cell.height * term_size.rows as f32) / 2.).max(px(0.));
            }
            let origin = point((bounds.origin.x + left).round(), (bounds.origin.y + top).round());
            (term_size, origin, cell, font_size, thickness, config.generation())
        };

        if self.terminal.read(cx).size != term_size {
            self.terminal.update(cx, |terminal, _| terminal.resize(term_size));
        }

        let term_gen = self.terminal.read(cx).generation();
        let key = GridKey {
            term_gen,
            config_gen,
            zoom_bits: self.zoom.to_bits(),
            scale_bits: scale.to_bits(),
            bounds_bits: [
                f32::from(bounds.origin.x).to_bits(),
                f32::from(bounds.origin.y).to_bits(),
                f32::from(bounds.size.width).to_bits(),
                f32::from(bounds.size.height).to_bits(),
            ],
            hovered_mark: self.hovered_mark,
            search_key: self.search.as_ref().map(|(m, cur)| (Rc::as_ptr(m) as *const () as usize, m.len(), *cur)),
        };

        let mut cache = self.cache.borrow_mut();
        if cache.key.as_ref() == Some(&key) {
            return;
        }
        cache.rebuilt_started = Some(started);
        cache.key = Some(key);
        cache.origin = origin;
        cache.cell = cell;
        cache.font_size = font_size;
        cache.thickness = thickness;

        let (cols, rows) = (term_size.cols, term_size.rows);
        let (cell_width, cell_height) = (cell.width, cell.height);
        let geometry = Geometry { bounds, origin, cell, cols, rows, cursor: None };
        self.geometry.set(Some(geometry));

        let cell_bounds = |col: usize, row: usize, cells: usize| {
            let x = |col: usize| snap(origin.x + cell_width * col as f32, scale);
            let y = |row: usize| snap(origin.y + cell_height * row as f32, scale);
            Bounds::from_corners(point(x(col), y(row)), point(x(col + cells), y(row + 1)))
        };

        let config = cx.global::<Config>();
        let colors = &config.colors;
        let accent = config.accent();
        let ligatures = config.font.ligatures;
        let record_lag = crate::lag::enabled();
        let mut lag_hasher = record_lag.then(std::hash::DefaultHasher::new);

        let cache = &mut *cache;
        cache.backgrounds.clear();
        cache.found.clear();
        cache.block_cells.clear();
        cache.image_cells.clear();
        cache.marked.clear();
        cache.commands.clear();
        cache.runs.clear();
        cache.run_text.clear();
        cache.underlines.clear();
        cache.strikes.clear();
        cache.glyphs.clear();

        let ground;
        let behind;
        let ink;
        let cursor_color;
        let on_cursor;
        let pointer;
        let cursor;
        let default_bg_hsla = colors.primary.background.hsla();
        let has_commands = self.terminal.read(cx).has_commands();
        {
            let terminal = self.terminal.read(cx);
            let term = terminal.term.lock();
            let content = term.renderable_content();
            let offset = content.display_offset as i32;
            let overrides = content.colors;
            cache.ensure_palette(config_gen, overrides, colors);

            ground = palette::ground(overrides, colors);
            behind = ground.unwrap_or(colors.primary.background);
            let ink_rgb = palette::ink(overrides, colors);
            ink = ink_rgb.hsla();
            let (of_cursor, under_cursor) = palette::cursor(overrides, colors);
            (cursor_color, on_cursor) = (of_cursor.hsla(), under_cursor.hsla());
            // The theme's colors for the selection were chosen for the theme's
            // background: on one a program has set, they may be lost.
            let selection_rgb = colors.selection.background.filter(|_| ground.is_none());
            let selection_bg = selection_rgb.map(|c| c.hsla());
            const WASH: f32 = 0.28;
            let selected_on = selection_rgb.unwrap_or_else(|| palette::over(ink_rgb, WASH, behind));
            let selection_fg = colors.selection.text.filter(|_| ground.is_none()).map(|c| c.hsla());
            let mut run: Option<Run> = None;
            pointer = if self.hovered_mark.is_some() {
                CursorStyle::PointingHand
            } else if content.mode.intersects(TermMode::MOUSE_MODE) {
                CursorStyle::Arrow
            } else {
                CursorStyle::IBeam
            };

            let mut on_match = None;
            if let Some((matches, current)) = &self.search {
                on_match = current.and_then(|i| matches.get(i)).cloned();
                let (top, bottom) = (-offset, rows as i32 - 1 - offset);
                let first = matches.partition_point(|m| m.end().line.0 < top);
                for found_match in matches[first..].iter().take_while(|m| m.start().line.0 <= bottom) {
                    if Some(found_match) == on_match.as_ref() {
                        continue;
                    }
                    let (start, end) = (found_match.start(), found_match.end());
                    for line in start.line.0.max(top)..=end.line.0.min(bottom) {
                        let from = if line == start.line.0 { start.column.0 } else { 0 };
                        let to = if line == end.line.0 { end.column.0 } else { cols.saturating_sub(1) };
                        cache.found.push(((line + offset) as usize, from, to + 1 - from.min(to), accent.opacity(0.3)));
                    }
                }
            }

            let draw_bold_bright = colors.draw_bold_text_with_bright_colors;
            for indexed in content.display_iter {
                let row = indexed.point.line.0 + offset;
                if row < 0 || row as usize >= rows {
                    continue;
                }
                let (row, col) = (row as usize, indexed.point.column.0);
                let cell = indexed.cell;
                if cell.extra.is_some()
                    && let Some(link) = cell.hyperlink()
                {
                    let uri = link.uri();
                    if let Some((placement, image_col, image_row)) = graphics::cell_of(uri) {
                        cache.image_cells.push((row, col, placement, image_col, image_row));
                        continue;
                    }
                    if let Some((id, part)) = commands::cell_of(uri)
                        && part != commands::Part::Left
                    {
                        match cache.marked.last_mut() {
                            Some(last) if last.0 == id => last.2 = row,
                            _ => cache.marked.push((id, row, row)),
                        }
                    }
                }
                let flags = cell.flags;
                if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                let wide = flags.contains(Flags::WIDE_CHAR);
                let width = if wide { 2 } else { 1 };

                let fg_raw =
                    if flags.contains(Flags::BOLD) && draw_bold_bright { palette::brighten(cell.fg) } else { cell.fg };
                let (fg, bg) = if flags.contains(Flags::INVERSE) { (cell.bg, fg_raw) } else { (fg_raw, cell.bg) };
                let selected = content.selection.is_some_and(|s| s.contains(indexed.point));
                let mut fg_color = cache.palette.resolve(fg);
                if flags.contains(Flags::DIM) {
                    fg_color.a *= 0.6;
                }
                let default_bg = palette::bare(bg);
                if on_match.as_ref().is_some_and(|m| m.contains(&indexed.point)) {
                    push_background(&mut cache.backgrounds, row, col, width, accent);
                    fg_color = default_bg_hsla;
                } else if selected {
                    let wash = selection_bg.unwrap_or(Hsla { a: WASH, ..ink });
                    push_background(&mut cache.backgrounds, row, col, width, wash);
                    if let Some(color) = selection_fg {
                        fg_color = color;
                    } else {
                        let text = cache.palette.rgb(fg);
                        let seen = palette::selected(text, behind, ink_rgb, selected_on);
                        if seen != text {
                            fg_color = Hsla { a: fg_color.a, ..seen.hsla() };
                        }
                    }
                } else if !default_bg {
                    let bg_color = cache.palette.resolve(bg);
                    push_background(&mut cache.backgrounds, row, col, width, bg_color);
                }

                let underline = if flags.intersects(Flags::ALL_UNDERLINES) {
                    if flags.contains(Flags::UNDERCURL) {
                        Line::Curl
                    } else if flags.contains(Flags::DOUBLE_UNDERLINE) {
                        Line::Double
                    } else {
                        Line::Single
                    }
                } else {
                    Line::None
                };
                let strike = flags.contains(Flags::STRIKEOUT);
                let has_zerowidth = cell.extra.is_some() && cell.zerowidth().is_some();
                let shape = if !cell.c.is_ascii() && !wide && !flags.contains(Flags::HIDDEN) && !has_zerowidth {
                    blocks::shape(cell.c)
                } else {
                    None
                };
                if let Some(shape) = shape {
                    push_block(&mut cache.block_cells, row, col, shape, fg_color);
                }
                let c = if shape.is_some() { ' ' } else { cell.c };
                let hidden = flags.contains(Flags::HIDDEN);
                let blank = (c == ' ' || c == '\0' || hidden) && underline == Line::None && !strike;
                if blank {
                    if let Some(r) = run.as_mut() {
                        let plain = r.style.underline == Line::None && !r.style.strike;
                        if r.row == row && r.col + r.cells == col && plain {
                            cache.run_text.push(' ');
                            r.text_len += 1;
                            r.cells += width;
                            continue;
                        }
                    }
                    if let Some(done) = run.take() {
                        finish(&mut cache.runs, &mut cache.run_text, done);
                    }
                    continue;
                }

                if let Some(hasher) = lag_hasher.as_mut() {
                    use std::hash::Hash;
                    (row, col, c).hash(hasher);
                }

                let underline_color = if underline != Line::None && cell.extra.is_some() {
                    cell.underline_color().map(|color| cache.palette.resolve(color))
                } else {
                    None
                };
                let style = RunStyle {
                    fg: fg_color,
                    bold: flags.contains(Flags::BOLD),
                    italic: flags.contains(Flags::ITALIC),
                    underline,
                    underline_color,
                    strike,
                };

                // Record plain single-cell ASCII directly without shaping when ligatures are disabled.
                if !ligatures && !wide && !has_zerowidth && c.is_ascii() {
                    if let Some(done) = run.take() {
                        finish(&mut cache.runs, &mut cache.run_text, done);
                    }
                    let face_idx = face_index(style.bold, style.italic);
                    push_decorations(
                        cache.fonts.as_ref().unwrap(),
                        &mut cache.underlines,
                        &mut cache.strikes,
                        origin,
                        cell_width,
                        cell_height,
                        row,
                        col,
                        1,
                        face_idx,
                        &style,
                        thickness,
                    );
                    let byte = c as u8;
                    if !hidden && (ASCII_FIRST..=0x7e).contains(&byte) {
                        let font_cache = cache.fonts.as_mut().unwrap();
                        match font_cache.ascii_glyph(face_idx, byte, window.text_system()) {
                            AsciiSlot::Direct { font_id, glyph_id, x, y } => {
                                cache.glyphs.push(CachedGlyph {
                                    origin: point(
                                        origin.x + cell_width * col as f32 + x,
                                        origin.y + cell_height * row as f32 + y,
                                    ),
                                    font_id,
                                    glyph_id,
                                    color: style.fg,
                                    is_emoji: false,
                                });
                            },
                            AsciiSlot::Complex | AsciiSlot::Unknown => {
                                let text_start = cache.run_text.len();
                                cache.run_text.push(c);
                                cache.runs.push(Run {
                                    row,
                                    col,
                                    cells: 1,
                                    text_start,
                                    text_len: cache.run_text.len() - text_start,
                                    style,
                                    ascii_only: false,
                                });
                            },
                        }
                    }
                    continue;
                }

                let continues = run.as_ref().is_some_and(|r| {
                    r.row == row && r.col + r.cells == col && r.style == style && !wide && !has_zerowidth
                });
                if !continues {
                    if let Some(done) = run.take() {
                        finish(&mut cache.runs, &mut cache.run_text, done);
                    }
                    let text_start = cache.run_text.len();
                    run = Some(Run { row, col, cells: 0, text_start, text_len: 0, style, ascii_only: true });
                }
                let current = run.as_mut().unwrap();
                let ch = if hidden || c == '\0' { ' ' } else { c };
                let before_len = cache.run_text.len();
                cache.run_text.push(ch);
                if !ch.is_ascii() || has_zerowidth || wide {
                    current.ascii_only = false;
                }
                if has_zerowidth && !hidden {
                    for &extra in cell.zerowidth().into_iter().flatten() {
                        cache.run_text.push(extra);
                    }
                }
                current.text_len += cache.run_text.len() - before_len;
                current.cells += width;
                if wide || has_zerowidth {
                    finish(&mut cache.runs, &mut cache.run_text, run.take().unwrap());
                }
            }
            if let Some(done) = run.take() {
                finish(&mut cache.runs, &mut cache.run_text, done);
            }

            let cursor_point = content.cursor.point;
            let row = cursor_point.line.0 + offset;
            let shape = content.cursor.shape;
            let visible = shape != CursorShape::Hidden
                && row >= 0
                && (row as usize) < rows
                && content.mode.contains(TermMode::SHOW_CURSOR);
            cursor = visible.then(|| {
                let under = &term.grid()[cursor_point];
                let wide = under.flags.contains(Flags::WIDE_CHAR);
                (row as usize, cursor_point.column.0, if wide { 2 } else { 1 }, shape, under.c, under.flags)
            });

            if has_commands && !cache.marked.is_empty() {
                let log = terminal.commands.lock().unwrap();
                for &(id, first, last) in &cache.marked {
                    let Some(command) = log.get(id) else { continue };
                    let hovered = self.hovered_mark == Some(id);
                    let color = match command.status() {
                        Status::Typed => continue,
                        Status::Running => accent,
                        Status::Ended(_) if command.failed() => colors.normal.red.hsla(),
                        Status::Ended(_) => ink.opacity(if hovered { 0.7 } else { 0.3 }),
                    };
                    cache.commands.push((id, first, last, color));
                }
            }
        }

        if let Some(mut hasher) = lag_hasher {
            use std::hash::{Hash, Hasher};
            cursor.map(|(row, col, ..)| (row, col)).hash(&mut hasher);
            cache.lag_content = Some(hasher.finish());
        } else {
            cache.lag_content = None;
        }

        cache.rects.clear();
        for &(row, col, cells, color) in &cache.backgrounds {
            cache.rects.push((cell_bounds(col, row, cells), color));
        }
        cache.search_rects.clear();
        for &(row, col, cells, color) in &cache.found {
            cache.search_rects.push((cell_bounds(col, row, cells), color));
        }

        let strip = origin.x - bounds.origin.x;
        cache.pills.clear();
        let mut spots = self.marks.borrow_mut();
        spots.clear();
        if strip >= px(4.) {
            for &(id, first, last, color) in &cache.commands {
                let lines = cell_bounds(0, first, 1).union(&cell_bounds(0, last, 1));
                let width = px(if self.hovered_mark == Some(id) { 5. } else { 3. }).min(strip - px(1.));
                let inset = (cell_height * 0.18).round();
                let left = snap(bounds.origin.x + (strip - width) / 2., scale);
                let pill = Bounds::from_corners(
                    point(left, lines.top() + inset),
                    point(snap(left + width, scale), lines.bottom() - inset),
                );
                cache.pills.push((pill, color));
                let spot = Bounds::from_corners(point(bounds.origin.x, lines.top()), point(origin.x, lines.bottom()));
                spots.push(MarkSpot { id, row: first, bounds: spot });
            }
        }
        drop(spots);

        cache.fills.clear();
        for &(row, col, cells, shape, color) in &cache.block_cells {
            let color = color.opacity(shape.cover);
            cache.fills.extend(shape.rects(cell_bounds(col, row, cells), scale).map(|rect| (rect, color)));
        }

        // Coalesce contiguous image cells horizontally, then vertically (O(N) via HashMap for big images).
        cache.pieces.clear();
        for &(row, col, placement, image_col, image_row) in &cache.image_cells {
            if let Some(p) = cache.pieces.last_mut()
                && (p.0, p.3, p.4, p.6) == (row, 1, placement, image_row)
                && p.1 + p.2 == col
                && p.5 + p.2 == image_col
            {
                p.2 += 1;
                continue;
            }
            cache.pieces.push((row, col, 1, 1, placement, image_col, image_row));
        }
        cache.blocks.clear();
        if cache.pieces.len() > 8 {
            cache.block_index.clear();
            for &piece in &cache.pieces {
                let key = (piece.1, piece.2, piece.4, piece.5);
                if let Some(&idx) = cache.block_index.get(&key) {
                    let b = &mut cache.blocks[idx];
                    if b.0 + b.3 == piece.0 && b.6 + b.3 == piece.6 {
                        b.3 += 1;
                        continue;
                    }
                }
                let idx = cache.blocks.len();
                cache.blocks.push(piece);
                cache.block_index.insert(key, idx);
            }
        } else {
            for &piece in &cache.pieces {
                let above = cache.blocks.iter_mut().find(|b| {
                    (b.1, b.2, b.4, b.5) == (piece.1, piece.2, piece.4, piece.5)
                        && b.0 + b.3 == piece.0
                        && b.6 + b.3 == piece.6
                });
                match above {
                    Some(block) => block.3 += 1,
                    None => cache.blocks.push(piece),
                }
            }
        }
        cache.images.clear();
        if !cache.blocks.is_empty() {
            let terminal = self.terminal.read(cx);
            let store = terminal.images.lock().unwrap();
            for &(row, col, width, height, placement, image_col, image_row) in &cache.blocks {
                let Some(placement) = store.placement(placement) else { continue };
                let cell_origin = |col: f32, row: f32| point(origin.x + cell_width * col, origin.y + cell_height * row);
                cache.images.push(ImageLayout {
                    clip: Bounds::new(
                        cell_origin(col as f32, row as f32),
                        size(cell_width * width as f32, cell_height * height as f32),
                    ),
                    bounds: Bounds::new(
                        cell_origin(col as f32 - image_col as f32, row as f32 - image_row as f32),
                        size(cell_width * placement.extent.0, cell_height * placement.extent.1),
                    ),
                    image: placement.image.render.clone(),
                });
            }
        }

        // Convert buffered runs (when ligatures are enabled, or non-ASCII / wide / combining cells)
        // into flat `CachedGlyph` entries without retaining 2.9 KiB `ShapedLine` structs.
        let text_system = window.text_system();
        let font_cache = cache.fonts.as_mut().unwrap();
        for run in &cache.runs {
            let text = &cache.run_text[run.text_start..run.text_start + run.text_len];
            let face_idx = face_index(run.style.bold, run.style.italic);
            push_decorations(
                font_cache,
                &mut cache.underlines,
                &mut cache.strikes,
                origin,
                cell_width,
                cell_height,
                run.row,
                run.col,
                run.cells,
                face_idx,
                &run.style,
                thickness,
            );
            let can_direct_ascii = run.ascii_only && (!ligatures || !may_have_ligature(text.as_bytes()));
            let mut emitted_direct = false;
            if can_direct_ascii {
                let start_len = cache.glyphs.len();
                emitted_direct = true;
                let row_y = origin.y + cell_height * run.row as f32;
                for (offset, &byte) in text.as_bytes().iter().enumerate() {
                    if byte == b' ' {
                        continue;
                    }
                    if !(ASCII_FIRST..=0x7e).contains(&byte) {
                        emitted_direct = false;
                        break;
                    }
                    match font_cache.ascii_glyph(face_idx, byte, text_system) {
                        AsciiSlot::Direct { font_id, glyph_id, x, y } => {
                            cache.glyphs.push(CachedGlyph {
                                origin: point(origin.x + cell_width * (run.col + offset) as f32 + x, row_y + y),
                                font_id,
                                glyph_id,
                                color: run.style.fg,
                                is_emoji: false,
                            });
                        },
                        AsciiSlot::Complex | AsciiSlot::Unknown => {
                            emitted_direct = false;
                            break;
                        },
                    }
                }
                if !emitted_direct {
                    cache.glyphs.truncate(start_len);
                }
            }
            if !emitted_direct {
                let glyph_count = text.chars().count();
                let advance = cell_width * (run.cells as f32 / glyph_count.max(1) as f32).max(1.);
                let text_run = TextRun {
                    len: text.len(),
                    font: font_cache.faces[face_idx].clone(),
                    color: run.style.fg,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let layout = text_system.layout_line(text, font_size, &[text_run], Some(advance));
                let baseline_y = (cell_height - layout.ascent - layout.descent) / 2. + layout.ascent;
                let row_x = origin.x + cell_width * run.col as f32;
                let row_y = origin.y + cell_height * run.row as f32;
                for shaped_run in &layout.runs {
                    for glyph in &shaped_run.glyphs {
                        cache.glyphs.push(CachedGlyph {
                            origin: point(row_x + glyph.position.x, row_y + baseline_y + glyph.position.y),
                            font_id: shaped_run.font_id,
                            glyph_id: glyph.id,
                            color: run.style.fg,
                            is_emoji: glyph.is_emoji,
                        });
                    }
                }
            }
        }

        cache.ground = ground.map(|c| c.hsla());
        cache.behind = Some(behind);
        cache.ink = ink;
        cache.cursor_color = cursor_color;
        cache.on_cursor = on_cursor;
        cache.pointer = pointer;
        cache.cursor = cursor;
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        _: &mut App,
    ) {
        let cache = self.cache.borrow();
        if let Some(ground) = cache.ground {
            window.paint_quad(fill(bounds, ground));
        }
        // Group non-overlapping batches into single layers so `BoundsTree::insert` runs once
        // per layer instead of once per cell or styled run.
        if !cache.rects.is_empty() || !cache.pills.is_empty() {
            window.paint_layer(bounds, |window| {
                for &(rect, color) in &cache.rects {
                    window.paint_quad(fill(rect, color));
                }
                for &(pill, color) in &cache.pills {
                    let radius = pill.size.width / 2.;
                    window.paint_quad(quad(pill, radius, color, px(0.), transparent_black(), BorderStyle::default()));
                }
            });
        }
        if !cache.search_rects.is_empty() {
            window.paint_layer(bounds, |window| {
                for &(rect, color) in &cache.search_rects {
                    window.paint_quad(fill(rect, color));
                }
            });
        }
        if !cache.images.is_empty() {
            window.paint_layer(bounds, |window| {
                for image in &cache.images {
                    let _ =
                        window.paint_image(image.clip, image.bounds, Corners::default(), image.image.clone(), 0, false);
                }
            });
        }
        if !cache.fills.is_empty() {
            window.paint_layer(bounds, |window| {
                for &(rect, color) in &cache.fills {
                    window.paint_quad(fill(rect, color));
                }
            });
        }
        if !cache.glyphs.is_empty() || !cache.underlines.is_empty() || !cache.strikes.is_empty() {
            let font_size = cache.font_size;
            window.paint_layer(bounds, |window| {
                for (origin, width, style) in &cache.underlines {
                    window.paint_underline(*origin, *width, style);
                }
                for glyph in &cache.glyphs {
                    if glyph.is_emoji {
                        let _ = window.paint_emoji(glyph.origin, glyph.font_id, glyph.glyph_id, font_size);
                    } else {
                        let _ = window.paint_glyph(glyph.origin, glyph.font_id, glyph.glyph_id, font_size, glyph.color);
                    }
                }
                for (origin, width, style) in &cache.strikes {
                    window.paint_strikethrough(*origin, *width, style);
                }
            });
        }
    }
}

/// Overlay drawn over [`GridView`] for the cursor, IME preedit, hovered link underline,
/// and mouse/keyboard input handling. Animates at display refresh rate without dirtying the grid.
pub struct TerminalElement {
    pub terminal: Entity<Terminal>,
    pub view: Entity<TerminalView>,
    pub focus: FocusHandle,
    pub geometry: Rc<StdCell<Option<Geometry>>>,
    pub cache: Rc<RefCell<GridCache>>,
    /// Whether the window and this terminal have the keyboard.
    pub focused: bool,
    /// The blink's current half, and when it began.
    pub cursor_on: bool,
    pub blink_at: Instant,
    pub motion: Rc<StdCell<Motion>>,
    /// The cells of the link a click would follow: row, column, length.
    pub link: Vec<(usize, usize, usize)>,
    /// Text an input method is composing, shown at the cursor.
    pub composing: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Line {
    None,
    Single,
    Double,
    Curl,
}

#[derive(Clone, PartialEq)]
struct RunStyle {
    fg: Hsla,
    bold: bool,
    italic: bool,
    underline: Line,
    underline_color: Option<Hsla>,
    strike: bool,
}

/// Cells in a row that share a style, sliced out of `GridCache::run_text`.
struct Run {
    row: usize,
    col: usize,
    /// How many cells the text covers so far.
    cells: usize,
    text_start: usize,
    text_len: usize,
    style: RunStyle,
    ascii_only: bool,
}

enum CursorGlyph {
    Direct { font_id: FontId, glyph_id: GlyphId, offset: Point<Pixels>, color: Hsla, font_size: Pixels },
    Shaped(Box<ShapedLine>),
}

struct CursorLayout {
    bounds: Bounds<Pixels>,
    shape: CursorShape,
    color: Hsla,
    /// The light the cursor gives off: how bright, and how far it reaches.
    glow: Option<(f32, f32)>,
    /// Its corners are round.
    rounded: bool,
    /// How thick a beam or an underline is.
    stroke: Pixels,
    /// The character under a block cursor, in the cursor's text color.
    text: Option<CursorGlyph>,
    /// A block element under a block cursor, in that color.
    block: Option<(blocks::Shape, Hsla)>,
}

/// A part of an image, as far as its cells are on screen.
struct ImageLayout {
    /// The cells.
    clip: Bounds<Pixels>,
    /// The whole image, of which the cells show a part.
    bounds: Bounds<Pixels>,
    image: Arc<RenderImage>,
}

pub struct Layout {
    hitbox: Hitbox,
    cell: Size<Pixels>,
    /// What is drawn over the text: the line under a link, IME preedit backing.
    marks: Vec<(Bounds<Pixels>, Hsla)>,
    composing: Option<(Point<Pixels>, ShapedLine)>,
    cursor: Option<CursorLayout>,
    pointer: CursorStyle,
}

impl IntoElement for TerminalElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = Layout;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let mut style = Style { position: Position::Absolute, ..Style::default() };
        style.inset.top = px(0.).into();
        style.inset.right = px(0.).into();
        style.inset.bottom = px(0.).into();
        style.inset.left = px(0.).into();
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Layout {
        let overlay_started = Instant::now();
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let scale = window.scale_factor();
        let config = cx.global::<Config>();
        let accent = config.accent();

        let mut cache = self.cache.borrow_mut();
        let started = cache.rebuilt_started.take().unwrap_or(overlay_started);
        let origin = cache.origin;
        let cell = cache.cell;
        let (cell_width, cell_height) = (cell.width, cell.height);
        let font_size = cache.font_size;
        let thickness = cache.thickness;
        let behind = cache.behind.unwrap_or(config.colors.primary.background);
        let ink = cache.ink;
        let cursor_color = cache.cursor_color;
        let on_cursor = cache.on_cursor;
        let pointer = cache.pointer;
        let content_hash = cache.lag_content;
        let raw_cursor = cache.cursor;

        let cell_bounds = |col: usize, row: usize, cells: usize| {
            let x = |col: usize| snap(origin.x + cell_width * col as f32, scale);
            let y = |row: usize| snap(origin.y + cell_height * row as f32, scale);
            Bounds::from_corners(point(x(col), y(row)), point(x(col + cells), y(row + 1)))
        };

        let mut marks = Vec::with_capacity(self.link.len() + usize::from(self.composing.is_some()));
        for &(row, col, len) in &self.link {
            let cells = cell_bounds(col, row, len);
            let line = Bounds::new(
                point(cells.origin.x, cells.origin.y + cell_height - thickness - px(1.)),
                size(cells.size.width, thickness),
            );
            marks.push((line, accent));
        }

        let cursor_info = raw_cursor.and_then(|(row, col, cells, mut shape, c, flags)| {
            if !self.focused && shape != CursorShape::Hidden {
                shape = match config.cursor.unfocused {
                    Unfocused::Hollow => CursorShape::HollowBlock,
                    Unfocused::Same => shape,
                    Unfocused::Hidden => CursorShape::Hidden,
                };
            }
            (shape != CursorShape::Hidden).then_some((row, col, cells, shape, c, flags))
        });

        let mut composing = None;
        let mut composed = px(0.);
        if let (Some(text), Some((row, col, ..))) = (&self.composing, cursor_info)
            && let Some(font_cache) = cache.fonts.as_ref()
        {
            let run = TextRun {
                len: text.len(),
                font: font_cache.faces[0].clone(),
                color: ink,
                background_color: None,
                underline: Some(UnderlineStyle { thickness, color: Some(accent), wavy: false }),
                strikethrough: None,
            };
            let line = window.text_system().shape_line(text.clone().into(), font_size, &[run], None);
            let at = cell_bounds(col, row, 1).origin;
            composed = (line.width / cell_width).ceil() * cell_width;
            marks.push((Bounds::new(at, size(composed, cell_height)), behind.hsla()));
            composing = Some((at, line));
        }

        if let Some(mut geometry) = self.geometry.get() {
            geometry.cursor = cursor_info.map(|(row, col, cells, ..)| cell_bounds(col, row, cells));
            self.geometry.set(Some(geometry));
        }

        let now = Instant::now();
        let mut motion = self.motion.get();
        if cursor_info.is_none() {
            motion.shown = false;
        }
        let cell_of_cursor = cursor_info.map(|(row, col, ..)| (col, row));
        let mut glide = false;
        let cursor = cursor_info.map(|(row, col, cells, shape, c, flags)| {
            let fade = config.cursor.blink_fade as f32 / 1000.;
            let since = if fade > 0. { now.duration_since(self.blink_at).as_secs_f32() / fade } else { 1. };
            let dim = config.cursor.blink_dim;
            let lit = if !self.focused {
                1.
            } else if self.cursor_on {
                dim + (1. - dim) * since.min(1.)
            } else {
                1. - (1. - dim) * since.min(1.)
            };
            if self.focused && since < 1. {
                window.request_animation_frame();
            }
            let color = cursor_color.opacity(lit);
            let mut cursor_bounds = cell_bounds(col, row, cells);
            cursor_bounds.origin.x += composed;
            if config.cursor.smooth {
                let target =
                    (f32::from(cursor_bounds.origin.x - origin.x), f32::from(cursor_bounds.origin.y - origin.y));
                let glide_time = Duration::from_millis(config.cursor.glide_time);
                let ((x, y), moving) = motion.toward(target, now, glide_time);
                cursor_bounds.origin = point(origin.x + px(x), origin.y + px(y));
                glide = moving;
                if moving {
                    window.request_animation_frame();
                }
            }
            let on_cursor = on_cursor.opacity(lit);
            let block = blocks::shape(c)
                .filter(|_| shape == CursorShape::Block && cells == 1 && !flags.contains(Flags::HIDDEN))
                .map(|block| (block, on_cursor.opacity(block.cover)));
            let shown = c != ' ' && c != '\0' && !flags.contains(Flags::HIDDEN);
            let text = (shape == CursorShape::Block && shown && block.is_none()).then(|| {
                let face_idx = face_index(flags.contains(Flags::BOLD), flags.contains(Flags::ITALIC));
                if cells == 1
                    && c.is_ascii()
                    && (ASCII_FIRST..=0x7e).contains(&(c as u8))
                    && let Some(font_cache) = cache.fonts.as_mut()
                    && let AsciiSlot::Direct { font_id, glyph_id, x, y } =
                        font_cache.ascii_glyph(face_idx, c as u8, window.text_system())
                {
                    return CursorGlyph::Direct { font_id, glyph_id, offset: point(x, y), color: on_cursor, font_size };
                }
                let face = cache
                    .fonts
                    .as_ref()
                    .map(|f| f.faces[face_idx].clone())
                    .unwrap_or_else(|| font(config.font.family.clone()));
                let text = c.to_string();
                let run = TextRun {
                    len: text.len(),
                    font: face,
                    color: on_cursor,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                CursorGlyph::Shaped(Box::new(window.text_system().shape_line(
                    text.into(),
                    font_size,
                    &[run],
                    Some(cell_width * cells as f32),
                )))
            });
            let glow = (config.cursor.glow
                && config.cursor.glow_strength > 0.
                && self.focused
                && shape != CursorShape::HollowBlock)
                .then_some((config.cursor.glow_strength, config.cursor.glow_size));
            let stroke =
                px(config.cursor.thickness.unwrap_or_else(|| (f32::from(cell_height) / 9.).round().max(1.)).round());
            CursorLayout {
                bounds: cursor_bounds,
                shape,
                color,
                glow,
                rounded: config.cursor.rounded,
                stroke,
                text,
                block,
            }
        });
        self.motion.set(motion);

        if let Some(content) = content_hash {
            crate::lag::paint(&crate::lag::Paint {
                pane: self.terminal.entity_id().as_u64(),
                start: started,
                cursor: cell_of_cursor,
                drawn: cursor.as_ref().map(|cursor| {
                    let (x, y) = (cursor.bounds.origin.x - origin.x, cursor.bounds.origin.y - origin.y);
                    (f32::from(x) / f32::from(cell_width).max(1.), f32::from(y) / f32::from(cell_height).max(1.))
                }),
                moving: glide,
                content,
            });
        }

        Layout { hitbox, cell, marks, composing, cursor, pointer }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        layout: &mut Layout,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.handle_input(&self.focus, ElementInputHandler::new(bounds, self.view.clone()), cx);
        window.set_cursor_style(layout.pointer, &layout.hitbox);

        for &(rect, color) in &layout.marks {
            window.paint_quad(fill(rect, color));
        }
        if let Some((origin, line)) = &layout.composing {
            let _ = line.paint(*origin, layout.cell.height, TextAlign::Left, None, window, cx);
        }
        if let Some(cursor) = &layout.cursor {
            let b = cursor.bounds;
            let height = f32::from(layout.cell.height);
            let stroke = cursor.stroke.min(b.size.width).min(b.size.height);
            let round = |radius: f32| if cursor.rounded { radius } else { 0. };
            let lit = match cursor.shape {
                CursorShape::Beam => Bounds::new(b.origin, size(stroke, b.size.height)),
                CursorShape::Underline => {
                    Bounds::new(point(b.origin.x, b.origin.y + b.size.height - stroke), size(b.size.width, stroke))
                },
                _ => b,
            };
            if let Some((bright, far)) = cursor.glow {
                let light = |strength: f32, reach: f32| BoxShadow {
                    color: cursor.color.opacity((strength * bright).min(1.)),
                    offset: point(px(0.), px(0.)),
                    blur_radius: px(reach * far),
                    spread_radius: px(0.),
                    inset: false,
                };
                let lights = [light(0.5, height * 0.3), light(0.3, height * 1.2)];
                window.paint_drop_shadows(lit, Corners::all(px(round(2.))), &lights);
            }
            let solid = |bounds: Bounds<Pixels>, radius: f32| {
                quad(bounds, px(radius), cursor.color, px(0.), transparent_black(), BorderStyle::default())
            };
            match cursor.shape {
                CursorShape::Block => {
                    window.paint_quad(solid(lit, round(2.)));
                    if let Some(text) = &cursor.text {
                        match text {
                            CursorGlyph::Direct { font_id, glyph_id, offset, color, font_size } => {
                                let _ = window.paint_glyph(b.origin + *offset, *font_id, *glyph_id, *font_size, *color);
                            },
                            CursorGlyph::Shaped(line) => {
                                let _ = line.paint(b.origin, layout.cell.height, TextAlign::Left, None, window, cx);
                            },
                        }
                    }
                    if let Some((block, ink)) = cursor.block {
                        for rect in block.rects(b, window.scale_factor()) {
                            window.paint_quad(fill(rect, ink));
                        }
                    }
                },
                CursorShape::Beam | CursorShape::Underline => window.paint_quad(solid(lit, round(1.))),
                CursorShape::HollowBlock => {
                    let line = px(1.);
                    let (o, s) = (b.origin, b.size);
                    for edge in [
                        Bounds::new(o, size(s.width, line)),
                        Bounds::new(point(o.x, o.y + s.height - line), size(s.width, line)),
                        Bounds::new(o, size(line, s.height)),
                        Bounds::new(point(o.x + s.width - line, o.y), size(line, s.height)),
                    ] {
                        window.paint_quad(fill(edge, cursor.color));
                    }
                },
                CursorShape::Hidden => {},
            }
        }

        let view = self.view.clone();
        let hitbox = layout.hitbox.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox.is_hovered(window) {
                view.update(cx, |view, cx| view.mouse_down(event, window, cx));
            }
        });
        let view = self.view.clone();
        let hitbox = layout.hitbox.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                let hovered = hitbox.is_hovered(window);
                view.update(cx, |view, cx| view.mouse_move(event, hovered, window, cx));
            }
        });
        let view = self.view.clone();
        let hitbox = layout.hitbox.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                let hovered = hitbox.is_hovered(window);
                view.update(cx, |view, cx| view.mouse_up(event, hovered, window, cx));
            }
        });
        let view = self.view.clone();
        let hitbox = layout.hitbox.clone();
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                view.update(cx, |view, cx| view.scroll_wheel(event, window, cx));
            }
        });
    }
}

/// Fast heuristic for whether a same-style ASCII run could form a programming font ligature
/// (adjacent punctuation like `->`/`!=`/`::`, `www`, `0x`, or bracketed tags like `[ ]`/`[todo]`).
#[inline]
fn may_have_ligature(bytes: &[u8]) -> bool {
    if bytes.len() < 2 {
        return false;
    }
    let mut prev = bytes[0];
    if prev == b'[' {
        return true;
    }
    for &b in &bytes[1..] {
        if b == b'['
            || (prev.is_ascii_punctuation() && b.is_ascii_punctuation())
            || (prev == b'0' && (b == b'x' || b == b'X'))
            || (prev == b'w' && b == b'w')
            || (prev == b'f' && (b == b'i' || b == b'l'))
        {
            return true;
        }
        prev = b;
    }
    false
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn push_decorations(
    font_cache: &FontCache,
    underlines: &mut Vec<(Point<Pixels>, Pixels, UnderlineStyle)>,
    strikes: &mut Vec<(Point<Pixels>, Pixels, StrikethroughStyle)>,
    origin: Point<Pixels>,
    cell_width: Pixels,
    cell_height: Pixels,
    row: usize,
    col: usize,
    cells: usize,
    face_idx: usize,
    style: &RunStyle,
    thickness: Pixels,
) {
    if style.underline != Line::None {
        let color = Some(style.underline_color.unwrap_or(style.fg));
        let ustyle = match style.underline {
            Line::None => unreachable!(),
            Line::Single => UnderlineStyle { thickness, color, wavy: false },
            Line::Double => UnderlineStyle { thickness: thickness * 2., color, wavy: false },
            Line::Curl => UnderlineStyle { thickness, color, wavy: true },
        };
        let pos = point(
            origin.x + cell_width * col as f32,
            origin.y + cell_height * row as f32 + font_cache.underline_y[face_idx],
        );
        let width = cell_width * cells as f32;
        if let Some(last) = underlines.last_mut()
            && last.0.y == pos.y
            && (f32::from(last.0.x + last.1) - f32::from(pos.x)).abs() < 0.01
            && last.2 == ustyle
        {
            last.1 += width;
        } else {
            underlines.push((pos, width, ustyle));
        }
    }
    if style.strike {
        let sstyle = StrikethroughStyle { thickness, color: Some(style.fg) };
        let pos = point(
            origin.x + cell_width * col as f32,
            origin.y + cell_height * row as f32 + font_cache.strike_y[face_idx],
        );
        let width = cell_width * cells as f32;
        if let Some(last) = strikes.last_mut()
            && last.0.y == pos.y
            && (f32::from(last.0.x + last.1) - f32::from(pos.x)).abs() < 0.01
            && last.2 == sstyle
        {
            last.1 += width;
        } else {
            strikes.push((pos, width, sstyle));
        }
    }
}

/// Adds a cell's background, growing the rectangle before it when that one
/// ends where this cell starts and has the same color.
fn push_background(list: &mut Vec<(usize, usize, usize, Hsla)>, row: usize, col: usize, cells: usize, color: Hsla) {
    if let Some(last) = list.last_mut()
        && last.0 == row
        && last.1 + last.2 == col
        && last.3 == color
    {
        last.2 += cells;
        return;
    }
    list.push((row, col, cells, color));
}

/// Adds a cell's block element. A row of cells with the same one in the same
/// color is one entry, when the shape is the same across the cell's width.
fn push_block(
    list: &mut Vec<(usize, usize, usize, blocks::Shape, Hsla)>,
    row: usize,
    col: usize,
    shape: blocks::Shape,
    color: Hsla,
) {
    if let Some(last) = list.last_mut()
        && last.0 == row
        && last.1 + last.2 == col
        && last.3 == shape
        && last.4 == color
        && shape.spans_width()
    {
        last.2 += 1;
        return;
    }
    list.push((row, col, 1, shape, color));
}

/// Ends a run: the blank cells at its end are not text.
fn finish(runs: &mut Vec<Run>, run_text: &mut String, mut run: Run) {
    let slice = &run_text[run.text_start..run.text_start + run.text_len];
    let trimmed = slice.trim_end_matches(' ').len();
    if trimmed == 0 && run.style.underline == Line::None && !run.style.strike {
        run_text.truncate(run.text_start);
        return;
    }
    if run.style.underline == Line::None && !run.style.strike {
        run.cells -= run.text_len - trimmed;
        run.text_len = trimmed;
        run_text.truncate(run.text_start + trimmed);
    }
    runs.push(run);
}
