//! Incremental GPU cell-grid packer, cursor glide/blink-fade animator, block-element
//! coalescer, ligature overlay builder, command gutter pills, and Kitty image coalescer.
//!
//! When `terminal.generation()` is unchanged (pure cursor blink or smooth glide frames),
//! [`PanePainter::build`] neither locks `Term` nor writes a single byte into the pane's
//! persistently mapped `GpuCell` SSBO.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::blocks::{self, snap};
use crate::commands::{self, Status};
use crate::config::{Config, Unfocused};
use crate::fonts::{ASCII_FIRST, AtlasGlyph, FontSystem, GridMetrics, may_have_ligature};
use crate::palette::{self, PaletteLut};
use crate::render::{GpuCell, GpuQuad, ImageDraw, PaneDraw, Renderer, quad_flag, quad_kind};
use crate::terminal::Terminal;
use crate::ui_types::{Bounds, Hsla, Pixels, Point, Size, pack_rgba_u8, point, px, size};
use crate::vt::{Column, CursorShape, Flags, Line, Match, PackedColor, Point as GridPoint, TermMode, extra_flag};

/// Where a pane's grid sits on screen (logical pixels), for mouse-to-cell mapping.
#[derive(Clone, Copy, Debug)]
pub struct Geometry {
    pub bounds: Bounds<Pixels>,
    pub origin: Point<Pixels>,
    pub cell: Size<Pixels>,
    pub cols: usize,
    pub rows: usize,
    pub cursor: Option<Bounds<Pixels>>,
}

impl Geometry {
    pub fn cell_at(&self, position: Point<Pixels>) -> (usize, usize, bool) {
        let x = ((position.x - self.origin.x) / self.cell.width).max(0.0);
        let y = ((position.y - self.origin.y) / self.cell.height).max(0.0);
        let col = (x as usize).min(self.cols.saturating_sub(1));
        let row = (y as usize).min(self.rows.saturating_sub(1));
        (col, row, x.fract() >= 0.5)
    }
}

/// Interactive gutter hotspot for an OSC 133 command mark.
#[derive(Clone, Copy, Debug)]
pub struct MarkSpot {
    pub id: u32,
    #[allow(dead_code)]
    pub row: usize,
    pub bounds: Bounds<Pixels>,
}

/// Smooth cubic-eased cursor glide state.
#[derive(Clone, Copy, Default)]
pub struct Motion {
    from: (f32, f32),
    to: (f32, f32),
    start: Option<Instant>,
    shown: bool,
}

impl Motion {
    pub fn reset(&mut self) {
        self.shown = false;
        self.start = None;
    }

    fn at(&self, now: Instant, glide: Duration) -> ((f32, f32), bool) {
        let Some(start) = self.start else { return (self.to, false) };
        let t = now.duration_since(start).as_secs_f32() / glide.as_secs_f32().max(0.001);
        if t >= 1.0 {
            return (self.to, false);
        }
        let eased = 1.0 - (1.0 - t).powi(3);
        let lerp = |a: f32, b: f32| a + (b - a) * eased;
        ((lerp(self.from.0, self.to.0), lerp(self.from.1, self.to.1)), true)
    }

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

/// Snapshot of the character under the cursor so block-cursor contrast stays accurate during
/// zero-lock blink/glide frames.
#[derive(Clone, Copy)]
struct CursorCellInfo {
    col: usize,
    row: usize,
    shape: CursorShape,
    blinking: bool,
    wide: bool,
    ch: char,
    face_slot: usize,
    block: Option<blocks::Shape>,
    glyph: Option<AtlasGlyph>,
}

/// Retained per-pane CPU cache supporting row-level incremental SSBO packing and zero-lock animations.
#[derive(Default)]
pub struct PaneCache {
    term_gen: u64,
    config_gen: u64,
    palette_gen: u64,
    atlas_reset_gen: u64,
    search_key: (usize, Option<usize>, u64),
    hovered_mark: Option<u32>,
    cols: usize,
    rows: usize,
    origin_px: [f32; 2],
    cell_px: [f32; 2],
    had_selection: bool,
    display_offset: usize,
    palette: PaletteLut,
    ground: Option<u32>,
    cursor_color: Hsla,
    on_cursor: Hsla,
    cursor_info: Option<CursorCellInfo>,
    /// Per-row cached block-element fill quads + ligature/combining overlay quads (indexed by visible row).
    row_fills: Vec<Vec<GpuQuad>>,
    row_overlays: Vec<Vec<GpuQuad>>,
    pills: Vec<GpuQuad>,
    search_rects: Vec<GpuQuad>,
    images: Vec<ImageDraw>,
    pub mark_spots: Vec<MarkSpot>,
    pub content_hash: u64,
}

/// Inputs describing transient view state layered over the cached pane grid.
pub struct DrawParams<'a> {
    pub pane_id: u64,
    pub bounds_logical: Bounds<Pixels>,
    pub scale: f32,
    pub zoom: f32,
    pub focused: bool,
    pub cursor_on: bool,
    pub blink_at: Instant,
    pub inactive_dim: f32,
    pub hovered_link: &'a [(usize, usize, usize)],
    pub hovered_mark: Option<u32>,
    pub composing: Option<&'a str>,
    pub search_matches: &'a [Match],
    pub search_current: Option<usize>,
    pub search_gen: u64,
    pub now: Instant,
    pub win_clip: bool,
}

/// Output of packing and layering one pane for the current frame.
pub struct PaneBuildOut {
    pub draw: PaneDraw,
    pub geometry: Geometry,
    /// True when the pane needs continuous display-rate frames (smooth glide or active blink fade).
    pub animating: bool,
}

/// Computes `(origin_logical, metrics)` for a pane of `bounds_logical`.
pub fn pane_origin(
    bounds: Bounds<Pixels>,
    metrics: GridMetrics,
    cols: usize,
    rows: usize,
    config: &Config,
) -> Point<Pixels> {
    let pad = config.window.padding;
    let (ox, oy) = if config.window.dynamic_padding {
        let extra_x = (bounds.size.width.0 - pad.x * 2.0 - cols as f32 * metrics.cell_width).max(0.0);
        let extra_y = (bounds.size.height.0 - pad.y * 2.0 - rows as f32 * metrics.cell_height).max(0.0);
        (bounds.origin.x.0 + pad.x + extra_x * 0.5, bounds.origin.y.0 + pad.y + extra_y * 0.5)
    } else {
        (bounds.origin.x.0 + pad.x, bounds.origin.y.0 + pad.y)
    };
    point(snap(px(ox), metrics.scale), snap(px(oy), metrics.scale))
}

/// Packs any dirty rows directly into the pane's persistently mapped Vulkan SSBO and appends
/// background, pill, image, block-element, ligature, cursor, and dim quads into `quads`.
#[allow(clippy::too_many_arguments)]
pub fn build_pane(
    terminal: &Terminal,
    cache: &mut PaneCache,
    motion: &mut Motion,
    config: &Config,
    fonts: &mut FontSystem,
    renderer: &mut Renderer,
    params: &DrawParams<'_>,
    quads: &mut Vec<GpuQuad>,
) -> Result<PaneBuildOut, String> {
    let paint_start = Instant::now();
    let _ = fonts.sync(config, params.zoom, params.scale);
    let metrics = fonts.metrics;
    let scale = params.scale.max(0.5);

    let cols = terminal.size.cols.max(1);
    let rows = terminal.size.rows.max(1);
    let origin_log = pane_origin(params.bounds_logical, metrics, cols, rows, config);
    let origin_px = [(origin_log.x.0 * scale).round(), (origin_log.y.0 * scale).round()];
    let cell_px = [metrics.cell_w_px, metrics.cell_h_px];
    let pane_px = [
        (params.bounds_logical.origin.x.0 * scale).round(),
        (params.bounds_logical.origin.y.0 * scale).round(),
        (params.bounds_logical.size.width.0 * scale).round(),
        (params.bounds_logical.size.height.0 * scale).round(),
    ];
    let pane_clip = [pane_px[0], pane_px[1], pane_px[0] + pane_px[2], pane_px[1] + pane_px[3]];
    let wflag = if params.win_clip { quad_flag::WIN_CLIP } else { 0 };

    let term_gen = terminal.generation();
    let config_gen = config.generation();
    let search_key = (params.search_matches.len(), params.search_current, params.search_gen);
    let geom_changed = cache.cols != cols
        || cache.rows != rows
        || (cache.origin_px[0] - origin_px[0]).abs() > 0.01
        || (cache.origin_px[1] - origin_px[1]).abs() > 0.01
        || (cache.cell_px[0] - cell_px[0]).abs() > 0.01
        || (cache.cell_px[1] - cell_px[1]).abs() > 0.01;
    let atlas_reset = cache.atlas_reset_gen != fonts.atlas_reset_gen;
    let need_sync = cache.term_gen != term_gen
        || cache.config_gen != config_gen
        || cache.search_key != search_key
        || cache.hovered_mark != params.hovered_mark
        || geom_changed
        || atlas_reset;

    // Ensure pane SSBO exists; `reallocated` forces a full grid repack.
    let total_cells = cols * rows;
    if need_sync {
        // Free dropped Kitty textures lazily without locking when nothing is pending.
        if terminal.images.has_dropped()
            && let Ok(mut store) = terminal.images.lock()
        {
            let dropped = store.take_dropped(false);
            renderer.drop_images(&dropped);
        }

        let mut term = terminal.term.lock();
        let grid_cols = term.columns();
        let grid_rows = term.screen_lines();
        let use_cols = cols.min(grid_cols);
        let use_rows = rows.min(grid_rows);
        let offset = term.grid().display_offset();
        let selection = term.selection_range();
        let has_sel = selection.is_some();

        let palette_changed = cache.config_gen != config_gen || cache.palette_gen != term.palette_gen;
        if palette_changed {
            cache.palette.rebuild(term.colors(), &config.colors);
            cache.palette_gen = term.palette_gen;
        }
        let ground_rgb = palette::ground(term.colors(), &config.colors);
        cache.ground = ground_rgb.map(|c| {
            let a = (config.window.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
            pack_rgba_u8(c.0, c.1, c.2, a)
        });
        let behind = ground_rgb.unwrap_or(config.colors.primary.background);
        let ink = palette::ink(term.colors(), &config.colors);
        let (cur_rgb, on_cur_rgb) = palette::cursor(term.colors(), &config.colors);
        cache.cursor_color = cur_rgb.hsla();
        cache.on_cursor = on_cur_rgb.hsla();

        let sel_bg_rgb = config.colors.selection.background.unwrap_or(ink);
        let sel_bg_alpha: f32 = if config.colors.selection.background.is_some() { 1.0 } else { 0.28 };
        let sel_bg_u32 = pack_rgba_u8(sel_bg_rgb.0, sel_bg_rgb.1, sel_bg_rgb.2, (sel_bg_alpha * 255.0).round() as u8);
        let sel_on = palette::over(sel_bg_rgb, sel_bg_alpha, behind);
        let sel_fg_override = config.colors.selection.text.map(|c| pack_rgba_u8(c.0, c.1, c.2, 255));

        let (_, reallocated) = renderer.pane_cells_mut(params.pane_id, total_cells)?;
        let full_repack = reallocated
            || geom_changed
            || atlas_reset
            || palette_changed
            || cache.display_offset != offset
            || has_sel
            || cache.had_selection
            || term.grid_mut().take_all_dirty();

        if cache.row_fills.len() != rows {
            cache.row_fills.resize_with(rows, Vec::new);
            cache.row_overlays.resize_with(rows, Vec::new);
        }

        let bold_bright = config.colors.draw_bold_text_with_bright_colors;
        let ligatures_on = config.font.ligatures;
        let top_line = -(offset as i32);
        let baseline_px = metrics.baseline_px;
        let font_size_px = metrics.font_size_px;

        // Collect Kitty image cells across visible rows (only when `row.extra` carries images).
        let mut any_images = false;
        let mut raw_img_runs: Vec<(u32, usize, usize, usize, u16, u16)> = Vec::new();
        let mut ascii_run_buf: Vec<u8> = Vec::new();

        {
            let (gpu_cells, _) = renderer.pane_cells_mut(params.pane_id, total_cells)?;
            if full_repack && (use_cols < cols || use_rows < rows) {
                gpu_cells.fill(GpuCell::default());
            }

            for r in 0..use_rows {
                let line = Line(top_line + r as i32);
                let row = term.grid_mut().row_mut(line);
                if let Some(extra) = row.extra.as_ref()
                    && !extra.images.is_empty()
                {
                    any_images = true;
                    for &(col_u16, ic) in &extra.images {
                        let col = col_u16 as usize;
                        if col >= use_cols {
                            continue;
                        }
                        raw_img_runs.push((ic.placement, r, col, 1, ic.col, ic.row));
                    }
                }
                if !full_repack && !row.dirty {
                    continue;
                }
                row.dirty = false;
                let fills = &mut cache.row_fills[r];
                let overlays = &mut cache.row_overlays[r];
                fills.clear();
                overlays.clear();

                let row_y0 = (origin_px[1] + r as f32 * cell_px[1]).round();
                let row_y1 = (origin_px[1] + (r + 1) as f32 * cell_px[1]).round();
                let row_base = r * cols;
                let row_sel = selection.filter(|sr| line >= sr.start.line && line <= sr.end.line);

                let mut c = 0usize;
                while c < use_cols {
                    let cell = row.cells[c];
                    let flags = cell.flags;

                    // Determine drawn fg/bg respecting bold-as-bright, inverse, and selection.
                    let mut fg_p = cell.fg;
                    let mut bg_p = cell.bg;
                    if bold_bright && flags.contains(Flags::BOLD) {
                        fg_p = brighten_packed(fg_p);
                    }
                    if flags.contains(Flags::INVERSE) {
                        std::mem::swap(&mut fg_p, &mut bg_p);
                    }

                    let is_sel = row_sel.is_some_and(|sr| sr.contains(GridPoint::new(line, Column(c))));
                    let alpha_u8: u8 = if flags.contains(Flags::DIM) { 153 } else { 255 };
                    let bg_u32 = if is_sel {
                        sel_bg_u32
                    } else if bg_p.is_default_bg() {
                        0
                    } else {
                        cache.palette.resolve_packed_u32(bg_p, 255)
                    };
                    let fg_u32 = if is_sel {
                        if let Some(ov) = sel_fg_override {
                            (ov & 0x00ff_ffff) | (u32::from(alpha_u8) << 24)
                        } else {
                            let fg_rgb = cache.palette.resolve_packed_rgb(fg_p);
                            let picked = palette::selected(fg_rgb, behind, ink, sel_on);
                            pack_rgba_u8(picked.0, picked.1, picked.2, alpha_u8)
                        }
                    } else {
                        cache.palette.resolve_packed_u32(fg_p, alpha_u8)
                    };

                    let ul_kind = underline_bits(flags);
                    let ul_u32 = if ul_kind != 0 {
                        row.underline_color(c)
                            .map(|uc| cache.palette.resolve_packed_u32(uc, alpha_u8))
                            .unwrap_or(fg_u32)
                    } else {
                        0
                    };
                    let mut gflags = ul_kind;
                    if flags.contains(Flags::STRIKEOUT) {
                        gflags |= 8;
                    }

                    if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                        || flags.contains(Flags::HIDDEN)
                        || cell.c == b' ' as u32
                        || cell.c == 0
                    {
                        gpu_cells[row_base + c] =
                            GpuCell { fg: fg_u32, bg: bg_u32, ul: ul_u32, flags: gflags, ..GpuCell::default() };
                        c += 1;
                        continue;
                    }

                    let face_slot =
                        usize::from(flags.contains(Flags::BOLD)) | (usize::from(flags.contains(Flags::ITALIC)) << 1);

                    // Fast path: printable ASCII.
                    if (u32::from(ASCII_FIRST)..=0x7e).contains(&cell.c)
                        && (cell.extra_flags & extra_flag::ZEROWIDTH == 0)
                    {
                        let glyph = fonts.ascii_glyph(face_slot, cell.c as u8);
                        gpu_cells[row_base + c] = make_gpu_cell(fg_u32, bg_u32, ul_u32, gflags, glyph, baseline_px);
                        c += 1;
                        continue;
                    }

                    let ch = cell.ch();

                    // Seamless pixel-snapped Unicode block elements (U+2580..=U+259F).
                    if let Some(shape) = blocks::shape(ch) {
                        gpu_cells[row_base + c] =
                            GpuCell { fg: fg_u32, bg: bg_u32, ul: ul_u32, flags: gflags, ..GpuCell::default() };
                        let mut span_end = c + 1;
                        if shape.spans_width() {
                            while span_end < use_cols {
                                let nc = row.cells[span_end];
                                if nc.c != cell.c || nc.fg != cell.fg || nc.bg != cell.bg || nc.flags != flags {
                                    break;
                                }
                                let nsel =
                                    row_sel.is_some_and(|sr| sr.contains(GridPoint::new(line, Column(span_end))));
                                if nsel != is_sel {
                                    break;
                                }
                                gpu_cells[row_base + span_end] =
                                    GpuCell { fg: fg_u32, bg: bg_u32, ul: ul_u32, flags: gflags, ..GpuCell::default() };
                                span_end += 1;
                            }
                        }
                        let x0 = (origin_px[0] + c as f32 * cell_px[0]).round();
                        let x1 = (origin_px[0] + span_end as f32 * cell_px[0]).round();
                        let rect_log = Bounds::from_corners(
                            point(px(x0 / scale), px(row_y0 / scale)),
                            point(px(x1 / scale), px(row_y1 / scale)),
                        );
                        let cov_a = ((f32::from(alpha_u8) * shape.cover).round() as u32).min(255);
                        let fill_c = (fg_u32 & 0x00ff_ffff) | (cov_a << 24);
                        for part in shape.rects(rect_log, scale) {
                            let px0 = (part.left().0 * scale).round();
                            let py0 = (part.top().0 * scale).round();
                            let px1 = (part.right().0 * scale).round();
                            let py1 = (part.bottom().0 * scale).round();
                            fills.push(GpuQuad {
                                rect: [px0, py0, px1 - px0, py1 - py0],
                                clip: pane_clip,
                                color: fill_c,
                                kind: quad_kind::RECT,
                                flags: wflag,
                                ..GpuQuad::default()
                            });
                        }
                        c = span_end;
                        continue;
                    }

                    // General Unicode / wide CJK / emoji / combining characters.
                    if flags.contains(Flags::WIDE_CHAR) {
                        gflags |= 64;
                    }
                    let glyph = fonts.char_glyph(face_slot, ch, font_size_px);
                    gpu_cells[row_base + c] = make_gpu_cell(fg_u32, bg_u32, ul_u32, gflags, glyph, baseline_px);
                    if let Some(zw) = row.zerowidth(c) {
                        let cx = (origin_px[0] + c as f32 * cell_px[0]).round();
                        for &zch in zw {
                            let zg = fonts.char_glyph(face_slot, zch, font_size_px);
                            push_atlas_quad(overlays, cx, row_y0 + baseline_px, zg, fg_u32, pane_clip, wflag);
                        }
                    }
                    c += 1;
                }

                // Selective ligature shaping pass (only on same-style ASCII runs containing punctuation pairs etc.).
                if ligatures_on {
                    let occ = (row.occ as usize).min(use_cols);
                    let mut col = 0usize;
                    while col < occ {
                        let first = row.cells[col];
                        if !(u32::from(ASCII_FIRST)..=0x7e).contains(&first.c)
                            || first.flags.contains(Flags::HIDDEN)
                            || first.extra_flags & extra_flag::ZEROWIDTH != 0
                        {
                            col += 1;
                            continue;
                        }
                        let face_bits = first.flags & (Flags::BOLD | Flags::ITALIC);
                        let start = col;
                        ascii_run_buf.clear();
                        while col < occ {
                            let cur = row.cells[col];
                            if !(u32::from(ASCII_FIRST)..=0x7e).contains(&cur.c)
                                || (cur.flags & (Flags::BOLD | Flags::ITALIC)) != face_bits
                                || cur.flags.contains(Flags::HIDDEN)
                                || cur.extra_flags & extra_flag::ZEROWIDTH != 0
                            {
                                break;
                            }
                            ascii_run_buf.push(cur.c as u8);
                            col += 1;
                        }
                        if ascii_run_buf.len() >= 2 && may_have_ligature(&ascii_run_buf) {
                            // Verify the run shares one foreground color on the GPU (or recolor per cluster!).
                            let face_slot = usize::from(face_bits.contains(Flags::BOLD))
                                | (usize::from(face_bits.contains(Flags::ITALIC)) << 1);
                            let run_str = std::str::from_utf8(&ascii_run_buf).unwrap_or("");
                            let shaped = fonts.shape_grid_run(face_slot, run_str, font_size_px);
                            let mut has_diff = shaped.len() != ascii_run_buf.len();
                            if !has_diff {
                                for (k, sg) in shaped.iter().enumerate() {
                                    let base = fonts.ascii_glyph(face_slot, ascii_run_buf[k]);
                                    if sg.glyph.uv != base.uv {
                                        has_diff = true;
                                        break;
                                    }
                                }
                            }
                            if has_diff {
                                // Clear direct `has_glyph` bit in SSBO and emit exact shaped ligature glyphs.
                                let run_x = (origin_px[0] + start as f32 * cell_px[0]).round();
                                for k in 0..ascii_run_buf.len() {
                                    gpu_cells[row_base + start + k].flags &= !32;
                                }
                                for sg in shaped {
                                    let cl = (sg.cluster as usize).min(ascii_run_buf.len() - 1);
                                    let fg_c = gpu_cells[row_base + start + cl].fg;
                                    push_atlas_quad(
                                        overlays,
                                        (run_x + sg.x_px).round(),
                                        (row_y0 + baseline_px + sg.y_px).round(),
                                        sg.glyph,
                                        fg_c,
                                        pane_clip,
                                        wflag,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        // If rasterizing above overflowed and cleared the atlas, mark `atlas_reset_gen` different
        // so next call (or immediate pass) refreshes cleanly.
        if cache.atlas_reset_gen != fonts.atlas_reset_gen {
            cache.atlas_reset_gen = fonts.atlas_reset_gen;
        }

        // Coalesce visible Kitty inline images horizontally then vertically (O(N)).
        cache.images.clear();
        if any_images && let Ok(store) = terminal.images.lock() {
            raw_img_runs.sort_unstable_by_key(|&(p, r, c, _, _, _)| (p, r, c));
            let mut h_runs: Vec<(u32, usize, usize, usize, u16, u16)> = Vec::new();
            for item in raw_img_runs {
                if let Some(last) = h_runs.last_mut()
                    && last.0 == item.0
                    && last.1 == item.1
                    && last.2 + last.3 == item.2
                    && last.4 + last.3 as u16 == item.4
                    && last.5 == item.5
                {
                    last.3 += 1;
                } else {
                    h_runs.push(item);
                }
            }
            // Merge vertically adjacent identical-span slices via hash map.
            struct Strip {
                placement: u32,
                r0: usize,
                rows: usize,
                c0: usize,
                cols: usize,
                ic0: u16,
                ir0: u16,
            }
            let mut strips: Vec<Strip> = Vec::new();
            let mut open: HashMap<(u32, usize, usize, u16), usize> = HashMap::new();
            for (p, r, c, w, ic, ir) in h_runs {
                let key = (p, c, w, ic);
                if let Some(&idx) = open.get(&key) {
                    let s = &mut strips[idx];
                    if s.r0 + s.rows == r && s.ir0 + s.rows as u16 == ir {
                        s.rows += 1;
                        continue;
                    }
                }
                let idx = strips.len();
                strips.push(Strip { placement: p, r0: r, rows: 1, c0: c, cols: w, ic0: ic, ir0: ir });
                open.insert(key, idx);
            }
            for s in strips {
                let Some(pl) = store.placement(s.placement) else { continue };
                let (ew, eh) = (pl.extent.0.max(0.01), pl.extent.1.max(0.01));
                let full_x = origin_px[0] + (s.c0 as f32 - f32::from(s.ic0)) * cell_px[0];
                let full_y = origin_px[1] + (s.r0 as f32 - f32::from(s.ir0)) * cell_px[1];
                let full_w = ew * cell_px[0];
                let full_h = eh * cell_px[1];
                let clip_x0 = (origin_px[0] + s.c0 as f32 * cell_px[0]).max(pane_clip[0]);
                let clip_y0 = (origin_px[1] + s.r0 as f32 * cell_px[1]).max(pane_clip[1]);
                let clip_x1 = (origin_px[0] + (s.c0 + s.cols) as f32 * cell_px[0]).min(pane_clip[2]);
                let clip_y1 = (origin_px[1] + (s.r0 + s.rows) as f32 * cell_px[1]).min(pane_clip[3]);
                if clip_x1 > clip_x0 && clip_y1 > clip_y0 {
                    cache.images.push(ImageDraw {
                        image: pl.image.render.clone(),
                        rect: [full_x, full_y, full_w, full_h],
                        clip: [clip_x0, clip_y0, clip_x1, clip_y1],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        opacity: 1.0,
                        apply_win_clip: params.win_clip,
                    });
                }
            }
        }

        // Rebuild OSC 133 command gutter mark pills (zero work if shell never sent OSC 133).
        cache.pills.clear();
        cache.mark_spots.clear();
        if terminal.has_commands() && !term.mode().contains(TermMode::ALT_SCREEN) {
            let log = terminal.commands.lock().unwrap();
            let ui = config.ui();
            let accent = config.accent();
            let gutter_w_log = (origin_log.x.0 - params.bounds_logical.origin.x.0).max(0.0);
            let pill_w_px = (2.5 * scale).round().max(2.0);
            let mut r = 0usize;
            while r < use_rows {
                let line = Line(top_line + r as i32);
                if let Some(id) = commands::owner(&term, line) {
                    let start_r = r;
                    while r + 1 < use_rows && commands::owner(&term, Line(top_line + (r + 1) as i32)) == Some(id) {
                        r += 1;
                    }
                    let y0_log = origin_log.y.0 + start_r as f32 * metrics.cell_height;
                    let h_log = (r - start_r + 1) as f32 * metrics.cell_height;
                    cache.mark_spots.push(MarkSpot {
                        id,
                        row: start_r,
                        bounds: Bounds::new(
                            point(params.bounds_logical.origin.x, px(y0_log)),
                            size(px(gutter_w_log.max(8.0)), px(h_log)),
                        ),
                    });
                    if gutter_w_log >= 4.0 {
                        let hovered = params.hovered_mark == Some(id);
                        let cmd = log.get(id);
                        let status = cmd.map(|c| c.status());
                        let prism_tool = cmd.and_then(|c| c.text.as_deref()).and_then(crate::prism::classify_command);
                        let color = match (status, prism_tool) {
                            (Some(Status::Running), _) => accent.opacity(if hovered { 1.0 } else { 0.85 }),
                            (Some(Status::Ended(Some(code))), _) if code != 0 => {
                                config.colors.normal.red.hsla().opacity(if hovered { 1.0 } else { 0.85 })
                            },
                            (Some(Status::Ended(Some(0))), Some(crate::prism::PrismTool::Crux)) => {
                                config.colors.normal.green.hsla().opacity(if hovered { 1.0 } else { 0.72 })
                            },
                            (Some(Status::Ended(_)), Some(_)) => {
                                config.colors.normal.cyan.hsla().opacity(if hovered { 0.95 } else { 0.52 })
                            },
                            (Some(Status::Ended(_)), None) => ui.text.opacity(if hovered { 0.72 } else { 0.25 }),
                            _ => ui.text.opacity(if hovered { 0.6 } else { 0.16 }),
                        };
                        let bar_w_px =
                            if prism_tool.is_some() { (3.0 * scale).round().max(pill_w_px) } else { pill_w_px };
                        let bar_x_px = (pane_px[0] + ((gutter_w_log * scale) - bar_w_px) * 0.5).max(pane_px[0] + 1.0);
                        let inset = (3.0 * scale).min(cell_px[1] * 0.2);
                        let py0 = (origin_px[1] + start_r as f32 * cell_px[1] + inset).round();
                        let py1 = (origin_px[1] + (r + 1) as f32 * cell_px[1] - inset).round();
                        if py1 > py0 {
                            cache.pills.push(GpuQuad {
                                rect: [bar_x_px, py0, bar_w_px, py1 - py0],
                                clip: pane_clip,
                                color: color.pack_u32(),
                                kind: quad_kind::RECT,
                                flags: wflag,
                                p0: bar_w_px * 0.5,
                                ..GpuQuad::default()
                            });
                        }
                    }
                }
                r += 1;
            }
        }

        // Search match highlight rectangles.
        cache.search_rects.clear();
        if !params.search_matches.is_empty() {
            let accent = config.accent();
            let normal_c = accent.opacity(0.28).pack_u32();
            let cur_c = accent.opacity(0.62).pack_u32();
            let bot_line = top_line + use_rows as i32 - 1;
            for (idx, m) in params.search_matches.iter().enumerate() {
                let s = *m.start();
                let e = *m.end();
                if e.line.0 < top_line || s.line.0 > bot_line {
                    continue;
                }
                let col_c = if params.search_current == Some(idx) { cur_c } else { normal_c };
                let l0 = s.line.0.max(top_line);
                let l1 = e.line.0.min(bot_line);
                for l in l0..=l1 {
                    let row_i = (l - top_line) as usize;
                    let c0 = if l == s.line.0 { s.column.0.min(use_cols - 1) } else { 0 };
                    let c1 = if l == e.line.0 { e.column.0.min(use_cols - 1) } else { use_cols - 1 };
                    let x0 = (origin_px[0] + c0 as f32 * cell_px[0]).round();
                    let x1 = (origin_px[0] + (c1 + 1) as f32 * cell_px[0]).round();
                    let y0 = (origin_px[1] + row_i as f32 * cell_px[1]).round();
                    let y1 = (origin_px[1] + (row_i + 1) as f32 * cell_px[1]).round();
                    cache.search_rects.push(GpuQuad {
                        rect: [x0, y0, x1 - x0, y1 - y0],
                        clip: pane_clip,
                        color: col_c,
                        kind: quad_kind::RECT,
                        flags: wflag,
                        p0: (2.0 * scale).round(),
                        ..GpuQuad::default()
                    });
                }
            }
        }

        // Snapshot cursor cell info for zero-lock blink/glide redraws.
        let cstyle = term.cursor_style();
        let cpt = term.cursor.point;
        let vis_row = cpt.line.0 + offset as i32;
        cache.cursor_info = if cstyle.shape != CursorShape::Hidden && vis_row >= 0 && (vis_row as usize) < use_rows {
            let row_i = vis_row as usize;
            let col_i = cpt.column.0.min(use_cols.saturating_sub(1));
            let cell = term.grid().row(cpt.line).cells[col_i];
            let ch = cell.ch();
            let face_slot =
                usize::from(cell.flags.contains(Flags::BOLD)) | (usize::from(cell.flags.contains(Flags::ITALIC)) << 1);
            let block = blocks::shape(ch);
            let glyph = if block.is_none()
                && !cell.flags.contains(Flags::HIDDEN)
                && !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                && ch != ' '
                && ch != '\0'
            {
                if (u32::from(ASCII_FIRST)..=0x7e).contains(&cell.c) {
                    Some(fonts.ascii_glyph(face_slot, cell.c as u8))
                } else {
                    Some(fonts.char_glyph(face_slot, ch, font_size_px))
                }
            } else {
                None
            };
            Some(CursorCellInfo {
                col: col_i,
                row: row_i,
                shape: cstyle.shape,
                blinking: cstyle.blinking,
                wide: cell.flags.contains(Flags::WIDE_CHAR),
                ch,
                face_slot,
                block,
                glyph,
            })
        } else {
            None
        };

        #[cfg(feature = "lag")]
        if crate::lag::enabled() {
            cache.content_hash = term.content_hash();
        }

        cache.term_gen = term_gen;
        cache.config_gen = config_gen;
        cache.search_key = search_key;
        cache.hovered_mark = params.hovered_mark;
        cache.cols = cols;
        cache.rows = rows;
        cache.origin_px = origin_px;
        cache.cell_px = cell_px;
        cache.had_selection = has_sel;
        cache.display_offset = offset;
    } else {
        // Ensure SSBO stays mapped/valid (zero writes!).
        let _ = renderer.pane_cells_mut(params.pane_id, total_cells)?;
    }

    // 1) Pane ground quad (OSC 11 pane-specific background override).
    let g_start = quads.len() as u32;
    if let Some(ground_c) = cache.ground {
        quads.push(GpuQuad {
            rect: pane_px,
            clip: pane_clip,
            color: ground_c,
            kind: quad_kind::RECT,
            flags: wflag,
            ..GpuQuad::default()
        });
    }
    let ground_quads = g_start..quads.len() as u32;

    // 2) Pre-fg quads: gutter pills, search match highlights, seamless block elements.
    let pre_start = quads.len() as u32;
    quads.extend_from_slice(&cache.pills);
    quads.extend_from_slice(&cache.search_rects);
    for row_f in &cache.row_fills {
        quads.extend_from_slice(row_f);
    }
    let pre_fg_quads = pre_start..quads.len() as u32;

    // 3) Post-fg quads: shaped ligature & combining-mark glyphs, hovered link underlines, IME preedit, cursor, inactive dim.
    let post_start = quads.len() as u32;
    for row_o in &cache.row_overlays {
        quads.extend_from_slice(row_o);
    }

    // Hovered URL / file link underline.
    if !params.hovered_link.is_empty() {
        let link_c = config.accent().opacity(0.9).pack_u32();
        let stroke = metrics.stroke_px.max(1.0);
        for &(r, c, len) in params.hovered_link {
            let x0 = (origin_px[0] + c as f32 * cell_px[0]).round();
            let x1 = (origin_px[0] + (c + len) as f32 * cell_px[0]).round();
            let y0 = (origin_px[1] + r as f32 * cell_px[1] + metrics.underline_y_px).round();
            quads.push(GpuQuad {
                rect: [x0, y0, x1 - x0, stroke],
                clip: pane_clip,
                color: link_c,
                kind: quad_kind::RECT,
                flags: wflag,
                ..GpuQuad::default()
            });
        }
    }

    // IME preedit text rendered cleanly right at the cursor cell.
    if let Some(preedit) = params.composing
        && !preedit.is_empty()
        && let Some(ci) = cache.cursor_info
    {
        let px0 = (origin_px[0] + ci.col as f32 * cell_px[0]).round();
        let py0 = (origin_px[1] + ci.row as f32 * cell_px[1]).round();
        let (glyphs, adv, _asc, _lh) = fonts.layout_ui_text(preedit, metrics.font_size_logical, scale);
        let bw = adv.max(cell_px[0]);
        let bg = config.colors.primary.background.hsla().opacity(0.96).pack_u32();
        let fg = config.colors.primary.foreground.hsla().pack_u32();
        let acc = config.accent().pack_u32();
        quads.push(GpuQuad {
            rect: [px0, py0, bw, cell_px[1]],
            clip: pane_clip,
            color: bg,
            kind: quad_kind::RECT,
            flags: wflag,
            ..GpuQuad::default()
        });
        for sg in glyphs {
            push_atlas_quad(quads, (px0 + sg.x_px).round(), py0 + metrics.baseline_px, sg.glyph, fg, pane_clip, wflag);
        }
        quads.push(GpuQuad {
            rect: [px0, py0 + cell_px[1] - metrics.stroke_px.max(1.0), bw, metrics.stroke_px.max(1.0)],
            clip: pane_clip,
            color: acc,
            kind: quad_kind::RECT,
            flags: wflag,
            ..GpuQuad::default()
        });
    }

    // Cursor (smooth cubic glide + blink fade + 2-layer Gaussian warm glow).
    let mut animating = false;
    let mut drawn_cells: Option<(f32, f32)> = None;
    let mut cursor_bounds_log: Option<Bounds<Pixels>> = None;
    let mut cursor_cell_coord: Option<(usize, usize)> = None;
    let mut moving = false;

    if let Some(ci) = cache.cursor_info {
        cursor_cell_coord = Some((ci.col, ci.row));
        let target_c = (ci.col as f32, ci.row as f32);
        let (pos_c, is_moving) = if params.focused && config.cursor.smooth {
            motion.toward(target_c, params.now, Duration::from_millis(config.cursor.glide_time))
        } else {
            motion.reset();
            (target_c, false)
        };
        moving = is_moving;
        drawn_cells = Some(pos_c);
        if is_moving {
            animating = true;
        }

        let w_cells = if ci.wide { 2.0 } else { 1.0 };
        let cx_px = origin_px[0] + pos_c.0 * cell_px[0];
        let cy_px = origin_px[1] + pos_c.1 * cell_px[1];
        let cw_px = cell_px[0] * w_cells;
        let ch_px = cell_px[1];
        cursor_bounds_log =
            Some(Bounds::new(point(px(cx_px / scale), px(cy_px / scale)), size(px(cw_px / scale), px(ch_px / scale))));

        let shape = if params.focused {
            ci.shape
        } else {
            match config.cursor.unfocused {
                Unfocused::Hollow => CursorShape::HollowBlock,
                Unfocused::Same => ci.shape,
                Unfocused::Hidden => CursorShape::Hidden,
            }
        };

        if shape != CursorShape::Hidden {
            let mut alpha = 1.0f32;
            if params.focused && ci.blinking && config.cursor.blink {
                let dim = config.cursor.blink_dim.clamp(0.0, 1.0);
                let fade_ms = config.cursor.blink_fade;
                if fade_ms == 0 {
                    alpha = if params.cursor_on { 1.0 } else { dim };
                } else {
                    let elapsed = params.now.saturating_duration_since(params.blink_at).as_secs_f32() * 1000.0;
                    let t = (elapsed / fade_ms as f32).clamp(0.0, 1.0);
                    if t < 1.0 {
                        animating = true;
                    }
                    // Smoothstep ease across the fade window only; zero redraws while steady!
                    let ease = t * t * (3.0 - 2.0 * t);
                    alpha = if params.cursor_on { dim + (1.0 - dim) * ease } else { 1.0 - (1.0 - dim) * ease };
                }
            }

            let cur_color = cache.cursor_color.opacity(alpha);
            let stroke_px = config
                .cursor
                .thickness
                .map(|t| (t * scale).round())
                .unwrap_or_else(|| (ch_px / 9.0).round().max(1.5 * scale))
                .min(cw_px)
                .min(ch_px);
            let round = |r: f32| if config.cursor.rounded { r * scale } else { 0.0 };
            let lit = match shape {
                CursorShape::Beam => [cx_px, cy_px, stroke_px, ch_px],
                CursorShape::Underline => [cx_px, cy_px + ch_px - stroke_px, cw_px, stroke_px],
                _ => [cx_px, cy_px, cw_px, ch_px],
            };

            if params.focused && config.cursor.glow && config.cursor.glow_strength > 0.0 {
                let bright = config.cursor.glow_strength * alpha;
                let far = config.cursor.glow_size;
                for (strength, reach) in [(0.50f32, ch_px * 0.30), (0.30f32, ch_px * 1.20)] {
                    let ga = (strength * bright).clamp(0.0, 1.0);
                    if ga > 0.002 {
                        quads.push(GpuQuad {
                            rect: lit,
                            clip: pane_clip,
                            color: cache.cursor_color.opacity(ga).pack_u32(),
                            kind: quad_kind::SHADOW,
                            flags: wflag,
                            p0: reach * far,
                            p1: round(2.0),
                            ..GpuQuad::default()
                        });
                    }
                }
            }

            match shape {
                CursorShape::Block => {
                    quads.push(GpuQuad {
                        rect: lit,
                        clip: pane_clip,
                        color: cur_color.pack_u32(),
                        kind: quad_kind::RECT,
                        flags: wflag,
                        p0: round(2.0),
                        ..GpuQuad::default()
                    });
                    // When resting near the target cell, redraw the underlying glyph in `on_cursor` contrast color.
                    if !is_moving && alpha > 0.35 {
                        let ink_c = cache.on_cursor.opacity(alpha).pack_u32();
                        let cell_x0 = (origin_px[0] + ci.col as f32 * cell_px[0]).round();
                        let cell_y0 = (origin_px[1] + ci.row as f32 * cell_px[1]).round();
                        if let Some(g) = ci.glyph {
                            push_atlas_quad(quads, cell_x0, cell_y0 + metrics.baseline_px, g, ink_c, pane_clip, wflag);
                        } else if let Some(bshape) = ci.block {
                            let rect_log = Bounds::new(
                                point(px(cell_x0 / scale), px(cell_y0 / scale)),
                                size(px(cw_px / scale), px(ch_px / scale)),
                            );
                            for part in bshape.rects(rect_log, scale) {
                                let x0 = (part.left().0 * scale).round();
                                let y0 = (part.top().0 * scale).round();
                                let x1 = (part.right().0 * scale).round();
                                let y1 = (part.bottom().0 * scale).round();
                                quads.push(GpuQuad {
                                    rect: [x0, y0, x1 - x0, y1 - y0],
                                    clip: pane_clip,
                                    color: ink_c,
                                    kind: quad_kind::RECT,
                                    flags: wflag,
                                    ..GpuQuad::default()
                                });
                            }
                        } else {
                            let _ = (ci.ch, ci.face_slot);
                        }
                    }
                },
                CursorShape::Beam | CursorShape::Underline => {
                    quads.push(GpuQuad {
                        rect: lit,
                        clip: pane_clip,
                        color: cur_color.pack_u32(),
                        kind: quad_kind::RECT,
                        flags: wflag,
                        p0: round(1.0),
                        ..GpuQuad::default()
                    });
                },
                CursorShape::HollowBlock => {
                    quads.push(GpuQuad {
                        rect: lit,
                        clip: pane_clip,
                        color: cur_color.pack_u32(),
                        kind: quad_kind::HOLLOW,
                        flags: wflag,
                        p0: round(2.0),
                        p1: (1.0 * scale).round().max(1.0),
                        ..GpuQuad::default()
                    });
                },
                CursorShape::Hidden => {},
            }
        }
    } else {
        motion.reset();
    }

    // Inactive split pane dim overlay.
    if params.inactive_dim > 0.0 {
        let a = (params.inactive_dim.clamp(0.0, 1.0) * 255.0).round() as u8;
        quads.push(GpuQuad {
            rect: pane_px,
            clip: pane_clip,
            color: pack_rgba_u8(0, 0, 0, a),
            kind: quad_kind::RECT,
            flags: wflag,
            ..GpuQuad::default()
        });
    }
    let post_fg_quads = post_start..quads.len() as u32;

    crate::lag::paint(&crate::lag::Paint {
        pane: params.pane_id,
        start: paint_start,
        cursor: cursor_cell_coord,
        drawn: drawn_cells,
        moving,
        content: cache.content_hash,
    });

    let geometry = Geometry {
        bounds: params.bounds_logical,
        origin: origin_log,
        cell: size(px(metrics.cell_width), px(metrics.cell_height)),
        cols,
        rows,
        cursor: cursor_bounds_log,
    };

    let draw = PaneDraw {
        pane_id: params.pane_id,
        origin_px,
        cell_size_px: cell_px,
        cols: cols as u32,
        rows: rows as u32,
        underline_y_px: metrics.underline_y_px,
        strike_y_px: metrics.strike_y_px,
        stroke_px: metrics.stroke_px,
        scissor_px: [pane_px[0] as i32, pane_px[1] as i32, pane_px[2] as i32, pane_px[3] as i32],
        ground_quads,
        pre_fg_quads,
        post_fg_quads,
        images: cache.images.clone(),
    };

    Ok(PaneBuildOut { draw, geometry, animating })
}

#[inline]
fn make_gpu_cell(fg: u32, bg: u32, ul: u32, mut flags: u32, glyph: AtlasGlyph, baseline_px: f32) -> GpuCell {
    if glyph.uv[2] == 0 || glyph.uv[3] == 0 {
        return GpuCell { fg, bg, ul, flags, ..GpuCell::default() };
    }
    flags |= 32; // has_glyph
    if glyph.is_color {
        flags |= 16; // is_color
    }
    let top_from_cell =
        (baseline_px.round() as i32 - i32::from(glyph.top)).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
    let uv_xy = u32::from(glyph.uv[0]) | (u32::from(glyph.uv[1]) << 16);
    let uv_wh = u32::from(glyph.uv[2]) | (u32::from(glyph.uv[3]) << 16);
    let glyph_off = (glyph.left as u16 as u32) | ((top_from_cell as u16 as u32) << 16);
    GpuCell { fg, bg, ul, flags, uv_xy, uv_wh, glyph_off, pad: 0 }
}

#[inline]
pub fn push_atlas_quad(
    out: &mut Vec<GpuQuad>,
    pen_x_px: f32,
    baseline_y_px: f32,
    glyph: AtlasGlyph,
    color: u32,
    clip: [f32; 4],
    flags: u32,
) {
    if glyph.uv[2] == 0 || glyph.uv[3] == 0 {
        return;
    }
    let gx = pen_x_px + f32::from(glyph.left);
    let gy = baseline_y_px - f32::from(glyph.top);
    out.push(GpuQuad {
        rect: [gx, gy, f32::from(glyph.uv[2]), f32::from(glyph.uv[3])],
        clip,
        color,
        color2: 0,
        kind: if glyph.is_color { quad_kind::GLYPH_COLOR } else { quad_kind::GLYPH_MONO },
        flags,
        p0: f32::from(glyph.uv[0]),
        p1: f32::from(glyph.uv[1]),
        p2: f32::from(glyph.uv[2]),
        p3: f32::from(glyph.uv[3]),
    });
}

#[inline]
fn brighten_packed(c: PackedColor) -> PackedColor {
    if c.tag() != PackedColor::TAG_SPEC && c.index() < 8 { PackedColor::indexed(c.index() as u8 + 8) } else { c }
}

#[inline]
fn underline_bits(flags: Flags) -> u32 {
    if !flags.intersects(Flags::ALL_UNDERLINES) {
        return 0;
    }
    if flags.contains(Flags::UNDERCURL) {
        3
    } else if flags.contains(Flags::DOUBLE_UNDERLINE) {
        2
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        4
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        5
    } else {
        1
    }
}
