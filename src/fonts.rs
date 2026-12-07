//! Direct fontconfig font resolution, `swash` glyph rasterization, selective `rustybuzz`
//! shaping (for ligatures, combining marks, and complex runs), and shelf-packed GPU atlases.
//!
//! Opens only the 4 requested terminal faces and the UI face on startup (~5 `openat` calls),
//! resolving fallback fonts lazily per missing codepoint via `libfontconfig.so.1`.

use std::ffi::{CStr, CString};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use rustc_hash::FxHashMap;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::zeno::{Format, Vector};
use swash::{CacheKey, FontRef};

use crate::config::Config;

/// Printable ASCII range `0x21..=0x7E` (space `0x20` emits no glyph).
pub const ASCII_FIRST: u8 = 0x21;
pub const ASCII_COUNT: usize = (0x7e - 0x21) + 1;

/// Initial and maximum square dimension for the R8Unorm monochrome and RGBA8 color atlases.
const MONO_INIT: u32 = 512;
const MONO_MAX: u32 = 2048;
const COLOR_INIT: u32 = 512;
const COLOR_MAX: u32 = 2048;

/// A packed glyph sitting inside either the monochrome (`R8Unorm`) or color (`RGBA8`) atlas.
#[derive(Clone, Copy, Debug, Default)]
pub struct AtlasGlyph {
    /// Atlas pixel box `[x, y, width, height]`. Zero `width` means empty/whitespace glyph.
    pub uv: [u16; 4],
    /// Offset from cell/pen `(x, baseline_y)` in physical pixels (`left`, `top_above_baseline`).
    pub left: i16,
    pub top: i16,
    /// True when stored in the RGBA8 color emoji atlas rather than the R8Unorm alpha atlas.
    pub is_color: bool,
}

/// CPU-side shelf-packed texture atlas with incremental dirty-row tracking for Vulkan uploads.
pub struct Atlas {
    pub width: u32,
    pub height: u32,
    pub max_dim: u32,
    /// Bytes per pixel (`1` for R8Unorm, `4` for RGBA8).
    pub bpp: u32,
    pub pixels: Vec<u8>,
    /// Bumped whenever the atlas grows or resets (signals Vulkan to recreate the `VkImage`).
    pub layout_gen: u64,
    /// Dirty row range `[y0, y1)` waiting to be copied into Vulkan.
    pub dirty: Option<(u32, u32)>,
    cursor_x: u32,
    cursor_y: u32,
    shelf_h: u32,
}

impl Atlas {
    pub fn new(init_dim: u32, max_dim: u32, bpp: u32, lazy: bool) -> Self {
        let (width, height, pixels) = if lazy {
            (0, 0, Vec::new())
        } else {
            (init_dim, init_dim, vec![0u8; (init_dim * init_dim * bpp) as usize])
        };
        Self {
            width,
            height,
            max_dim,
            bpp,
            pixels,
            layout_gen: if lazy { 0 } else { 1 },
            dirty: if lazy { None } else { Some((0, init_dim)) },
            cursor_x: 1,
            cursor_y: 1,
            shelf_h: 0,
        }
    }

    pub fn clear(&mut self) {
        if self.width == 0 {
            return;
        }
        self.pixels.fill(0);
        self.cursor_x = 1;
        self.cursor_y = 1;
        self.shelf_h = 0;
        self.dirty = Some((0, self.height));
        self.layout_gen = self.layout_gen.wrapping_add(1);
    }

    /// Allocates a `(w, h)` slot with 1-px padding and blits `src`, growing up to `max_dim` if needed.
    /// Returns `None` if the atlas is full and the caller should clear glyph caches and retry.
    pub fn insert(&mut self, w: u32, h: u32, src: &[u8]) -> Option<[u16; 4]> {
        if w == 0 || h == 0 {
            return Some([0, 0, 0, 0]);
        }
        if self.width == 0 {
            let dim = if self.bpp == 1 { MONO_INIT } else { COLOR_INIT }.max(w + 4).max(h + 4).next_power_of_two();
            let dim = dim.min(self.max_dim);
            self.width = dim;
            self.height = dim;
            self.pixels = vec![0u8; (dim * dim * self.bpp) as usize];
            self.layout_gen = self.layout_gen.wrapping_add(1);
            self.dirty = Some((0, dim));
        }
        let pad_w = w + 1;
        let pad_h = h + 1;
        loop {
            if self.cursor_x + pad_w <= self.width && self.cursor_y + pad_h <= self.height {
                let x = self.cursor_x;
                let y = self.cursor_y;
                self.cursor_x += pad_w;
                self.shelf_h = self.shelf_h.max(pad_h);
                self.blit(x, y, w, h, src);
                return Some([x as u16, y as u16, w as u16, h as u16]);
            }
            // Start a new shelf.
            let next_y = self.cursor_y + self.shelf_h;
            if pad_w < self.width && next_y + pad_h <= self.height {
                self.cursor_x = 1 + pad_w;
                self.cursor_y = next_y;
                self.shelf_h = pad_h;
                self.blit(1, next_y, w, h, src);
                return Some([1, next_y as u16, w as u16, h as u16]);
            }
            // Try doubling atlas dimensions up to `max_dim`.
            if self.width < self.max_dim {
                let next_dim = (self.width * 2).min(self.max_dim);
                self.grow(next_dim);
            } else {
                return None;
            }
        }
    }

    fn grow(&mut self, new_dim: u32) {
        let mut next = vec![0u8; (new_dim * new_dim * self.bpp) as usize];
        let old_stride = (self.width * self.bpp) as usize;
        let new_stride = (new_dim * self.bpp) as usize;
        for row in 0..self.height as usize {
            next[row * new_stride..row * new_stride + old_stride]
                .copy_from_slice(&self.pixels[row * old_stride..(row + 1) * old_stride]);
        }
        self.width = new_dim;
        self.height = new_dim;
        self.pixels = next;
        self.layout_gen = self.layout_gen.wrapping_add(1);
        self.dirty = Some((0, new_dim));
    }

    fn blit(&mut self, x: u32, y: u32, w: u32, h: u32, src: &[u8]) {
        let row_bytes = (w * self.bpp) as usize;
        let stride = (self.width * self.bpp) as usize;
        let x_off = (x * self.bpp) as usize;
        for r in 0..h as usize {
            let dst_start = (y as usize + r) * stride + x_off;
            let src_start = r * row_bytes;
            self.pixels[dst_start..dst_start + row_bytes].copy_from_slice(&src[src_start..src_start + row_bytes]);
        }
        self.dirty = Some(match self.dirty {
            Some((y0, y1)) => (y0.min(y), y1.max(y + h)),
            None => (y, y + h),
        });
    }
}

/// Loaded font file bytes + face offset + cached swash key.
struct LoadedFace {
    data: Arc<Vec<u8>>,
    offset: u32,
    index: u32,
    key: CacheKey,
    #[allow(dead_code)]
    path: PathBuf,
    /// Optional variable-font `wght` value to apply (0 = use face's native weight).
    var_weight: f32,
}

impl LoadedFace {
    #[inline]
    fn as_swash(&self) -> FontRef<'_> {
        FontRef { data: &self.data, offset: self.offset, key: self.key }
    }

    fn as_rustybuzz(&self) -> Option<rustybuzz::Face<'_>> {
        let mut face = rustybuzz::Face::from_slice(&self.data, self.index)?;
        if self.var_weight > 0.0 {
            face.set_variations(&[rustybuzz::Variation {
                tag: rustybuzz::ttf_parser::Tag::from_bytes(b"wght"),
                value: self.var_weight,
            }]);
        }
        Some(face)
    }
}

/// Physical-pixel metrics for the active terminal grid font configuration.
#[derive(Clone, Copy, Debug)]
pub struct GridMetrics {
    /// Physical font size (`pt * 4/3 * zoom * scale`).
    pub font_size_px: f32,
    /// Logical font size (`pt * 4/3 * zoom`).
    pub font_size_logical: f32,
    /// Logical cell dimensions.
    pub cell_width: f32,
    pub cell_height: f32,
    /// Physical cell dimensions (exact pixels for crisp grid rendering).
    pub cell_w_px: f32,
    pub cell_h_px: f32,
    /// Distance from top of cell to baseline in physical pixels.
    pub baseline_px: f32,
    /// Underline Y offset from top of cell in physical pixels.
    pub underline_y_px: f32,
    /// Strikethrough Y offset from top of cell in physical pixels.
    pub strike_y_px: f32,
    /// Stroke thickness for underlines and strikethroughs in physical pixels.
    pub stroke_px: f32,
    pub scale: f32,
}

impl GridMetrics {
    pub fn grid_for_area(self, width_logical: f32, height_logical: f32, config: &Config) -> crate::terminal::TermSize {
        let pad = config.window.padding;
        crate::terminal::TermSize {
            cols: (((width_logical - pad.x * 2.0) / self.cell_width) as usize).max(2),
            rows: (((height_logical - pad.y * 2.0) / self.cell_height) as usize).max(1),
            cell_width: self.cell_width,
            cell_height: self.cell_height,
        }
    }
}

/// One shaped output glyph positioned relative to a run's start cell `(0, baseline)`.
#[derive(Clone, Copy, Debug)]
pub struct ShapedGlyph {
    pub glyph: AtlasGlyph,
    /// Horizontal offset from run origin in physical pixels.
    pub x_px: f32,
    /// Vertical offset from run baseline in physical pixels (+down).
    pub y_px: f32,
    /// 0-based byte cluster offset inside the input run text.
    pub cluster: u32,
}

/// Key identifying a rasterized glyph in the atlas: `(face_idx, glyph_id, quantized_size_px)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct GlyphKey {
    face: u16,
    glyph_id: u16,
    size_q: u16,
}

/// Font & glyph-atlas manager shared across all windows of the process.
pub struct FontSystem {
    faces: Vec<LoadedFace>,
    /// Deduplicates opened font files by `(path, index, quantized_weight)`.
    face_cache: FxHashMap<(PathBuf, u32, u16), u16>,
    /// Cached raw file bytes so regular/bold/italic sharing a TTC or variable TTF open only ONCE.
    file_bytes: FxHashMap<PathBuf, Arc<Vec<u8>>>,
    /// `[regular, bold, italic, bold_italic]` face indices for the current terminal grid family.
    grid_faces: [u16; 4],
    /// Face index for UI chrome (tabs, search bar, notices, tooltips).
    ui_face: u16,
    /// Active key for `(family, weight, bold_weight, ui_family)`.
    loaded_key: (String, u16, u16, Option<String>),
    /// Active physical grid font size quantized to quarter pixels.
    grid_size_q: u16,
    /// Active metrics.
    pub metrics: GridMetrics,
    /// Per-face O(1) ASCII glyph LUT (`0x21..=0x7E`), zero hashing on the hot path!
    ascii_lut: [[Option<AtlasGlyph>; ASCII_COUNT]; 4],
    /// General rasterized glyph cache `(face, glyph_id, size_q) -> AtlasGlyph`.
    glyph_cache: FxHashMap<GlyphKey, AtlasGlyph>,
    /// Lazy codepoint -> fallback face index cache (`(style_bits, char) -> Option<face_idx>`).
    fallback_cache: FxHashMap<(u8, char), Option<u16>>,
    /// Cached shaped complex/ligature runs keyed by hash of `(face_idx, size_q, ligatures, text)`.
    shape_cache: FxHashMap<u64, Vec<ShapedGlyph>>,
    /// Reusable `swash` rasterization context.
    scale_ctx: ScaleContext,
    pub mono_atlas: Atlas,
    pub color_atlas: Atlas,
    /// Monotonic counter bumped when the atlas is cleared (panes must re-pack dirty SSBOs).
    pub atlas_reset_gen: u64,
    /// Whether `ligatures` is enabled for the active grid config.
    ligatures: bool,
}

impl FontSystem {
    pub fn new(config: &Config, zoom: f32, scale: f32) -> Result<Self, String> {
        let mut sys = Self {
            faces: Vec::new(),
            face_cache: FxHashMap::default(),
            file_bytes: FxHashMap::default(),
            grid_faces: [0; 4],
            ui_face: 0,
            loaded_key: (String::new(), 0, 0, None),
            grid_size_q: 0,
            metrics: GridMetrics {
                font_size_px: 16.0,
                font_size_logical: 16.0,
                cell_width: 9.6,
                cell_height: 20.0,
                cell_w_px: 9.6,
                cell_h_px: 20.0,
                baseline_px: 15.0,
                underline_y_px: 17.0,
                strike_y_px: 10.0,
                stroke_px: 1.0,
                scale: 1.0,
            },
            ascii_lut: [[None; ASCII_COUNT]; 4],
            glyph_cache: FxHashMap::default(),
            fallback_cache: FxHashMap::default(),
            shape_cache: FxHashMap::default(),
            scale_ctx: ScaleContext::new(),
            mono_atlas: Atlas::new(MONO_INIT, MONO_MAX, 1, false),
            color_atlas: Atlas::new(COLOR_INIT, COLOR_MAX, 4, true),
            atlas_reset_gen: 1,
            ligatures: config.font.ligatures,
        };
        sys.sync(config, zoom, scale)?;
        Ok(sys)
    }

    /// Ensures the loaded faces and metrics match `(config, zoom, scale)`. Returns `true` if metrics changed.
    pub fn sync(&mut self, config: &Config, zoom: f32, scale: f32) -> Result<bool, String> {
        let scale = scale.max(0.5);
        let key =
            (config.font.family.clone(), config.font.weight, config.font.bold_weight, config.font.ui_family.clone());
        let font_size_logical = (config.font.size * 4.0 / 3.0 * zoom).clamp(5.0, 200.0);
        let font_size_px = font_size_logical * scale;
        let size_q = quantize_size(font_size_px);

        let faces_changed = self.loaded_key != key || self.faces.is_empty();
        if faces_changed {
            let family = &config.font.family;
            let w_reg = config.font.weight;
            let w_bold = config.font.bold_weight;
            let reg = self
                .resolve_and_load(family, w_reg, false)
                .or_else(|| self.resolve_and_load("monospace", w_reg, false))
                .ok_or_else(|| {
                    "this system has no font to draw text with. Install one: DejaVu, for example.".to_string()
                })?;
            let bold = self.resolve_and_load(family, w_bold, false).unwrap_or(reg);
            let italic = self.resolve_and_load(family, w_reg, true).unwrap_or(reg);
            let bold_italic = self.resolve_and_load(family, w_bold, true).unwrap_or(bold);
            let ui_wanted = config.font.ui_family.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let ui = ui_wanted
                .and_then(|fam| {
                    let loaded = self.resolve_exact_and_load(fam, 400, false);
                    if loaded.is_none() {
                        eprintln!("lumen: the font {fam:?} for lumen's own words can't be found, using the desktop's");
                    }
                    loaded
                })
                .or_else(|| self.resolve_and_load("sans-serif", 400, false))
                .unwrap_or(reg);

            self.grid_faces = [reg, bold, italic, bold_italic];
            self.ui_face = ui;
            self.loaded_key = key;
            self.ascii_lut = [[None; ASCII_COUNT]; 4];
            self.fallback_cache.clear();
            self.shape_cache.clear();
        }

        let lig_changed = self.ligatures != config.font.ligatures;
        if lig_changed {
            self.ligatures = config.font.ligatures;
            self.shape_cache.clear();
        }

        let new_metrics = self.compute_metrics(config, font_size_logical, font_size_px, scale);
        let size_changed = self.grid_size_q != size_q
            || (self.metrics.cell_w_px - new_metrics.cell_w_px).abs() > 0.001
            || (self.metrics.cell_h_px - new_metrics.cell_h_px).abs() > 0.001
            || (self.metrics.scale - scale).abs() > 0.001;

        if size_changed || faces_changed {
            self.grid_size_q = size_q;
            self.metrics = new_metrics;
            self.ascii_lut = [[None; ASCII_COUNT]; 4];
            self.shape_cache.clear();
            return Ok(true);
        }
        Ok(lig_changed)
    }

    fn compute_metrics(&self, config: &Config, font_size_logical: f32, font_size_px: f32, scale: f32) -> GridMetrics {
        let face = self.faces[self.grid_faces[0] as usize].as_swash();
        let m = face.metrics(&[]).scale(font_size_px);
        let gid_m = face.charmap().map('m');
        let adv_px = if gid_m != 0 {
            face.glyph_metrics(&[]).scale(font_size_px).advance_width(gid_m)
        } else {
            font_size_px * 0.6
        };
        let cell_w_px = (adv_px + config.font.letter_spacing * scale).max(1.0);
        // Round cell height to an integer physical pixel so horizontal edges stay razor sharp.
        let raw_h_px = (m.ascent + m.descent.abs()) * config.font.line_height;
        let cell_h_px = raw_h_px.ceil().max(1.0);
        let leading = (cell_h_px - (m.ascent + m.descent.abs())) * 0.5;
        let baseline_px = (leading + m.ascent).round();
        let stroke_px = (font_size_px / 14.0).round().max(1.0);
        let ul_off = if m.underline_offset != 0.0 {
            baseline_px - m.underline_offset
        } else {
            baseline_px + (m.descent.abs() * 0.45).max(1.0)
        };
        let underline_y_px = ul_off.round().clamp(baseline_px + 1.0, (cell_h_px - stroke_px).max(1.0));
        let strike_y_px = (baseline_px - m.ascent * 0.34).round().max(0.0);

        GridMetrics {
            font_size_px,
            font_size_logical,
            cell_width: cell_w_px / scale,
            cell_height: cell_h_px / scale,
            cell_w_px,
            cell_h_px,
            baseline_px,
            underline_y_px,
            strike_y_px,
            stroke_px,
            scale,
        }
    }

    /// Computes metrics for an arbitrary zoom without mutating the primary ASCII LUT unless matched.
    pub fn metrics_for(&self, config: &Config, zoom: f32, scale: f32) -> GridMetrics {
        let font_size_logical = (config.font.size * 4.0 / 3.0 * zoom).clamp(5.0, 200.0);
        self.compute_metrics(config, font_size_logical, font_size_logical * scale.max(0.5), scale.max(0.5))
    }

    /// O(1) lookup and lazy rasterization for printable ASCII (`0x21..=0x7E`) at active grid size.
    #[inline]
    pub fn ascii_glyph(&mut self, face_slot: usize, byte: u8) -> AtlasGlyph {
        let idx = (byte - ASCII_FIRST) as usize;
        if let Some(hit) = self.ascii_lut[face_slot][idx] {
            return hit;
        }
        let face_idx = self.grid_faces[face_slot];
        let gid = self.faces[face_idx as usize].as_swash().charmap().map(byte as char);
        let glyph = if gid != 0 {
            self.rasterize(face_idx, gid, self.metrics.font_size_px, self.grid_size_q)
        } else {
            self.char_glyph(face_slot, byte as char, self.metrics.font_size_px)
        };
        self.ascii_lut[face_slot][idx] = Some(glyph);
        glyph
    }

    /// Resolves and rasterizes a single Unicode character using the primary face or lazy fontconfig fallback.
    pub fn char_glyph(&mut self, face_slot: usize, ch: char, size_px: f32) -> AtlasGlyph {
        if ch == ' ' || ch == '\0' {
            return AtlasGlyph::default();
        }
        let size_q = quantize_size(size_px);
        let primary = self.grid_faces[face_slot];
        let gid = self.faces[primary as usize].as_swash().charmap().map(ch);
        if gid != 0 {
            return self.rasterize(primary, gid, size_px, size_q);
        }
        let style_bits = face_slot as u8;
        let fallback = if let Some(&cached) = self.fallback_cache.get(&(style_bits, ch)) {
            cached
        } else {
            let bold = style_bits & 1 != 0;
            let italic = style_bits & 2 != 0;
            let weight = if bold { self.loaded_key.2 } else { self.loaded_key.1 };
            let found = self.resolve_fallback_char(ch, weight, italic);
            self.fallback_cache.insert((style_bits, ch), found);
            found
        };
        if let Some(fb) = fallback {
            let gid = self.faces[fb as usize].as_swash().charmap().map(ch);
            if gid != 0 {
                return self.rasterize(fb, gid, size_px, size_q);
            }
        }
        AtlasGlyph::default()
    }

    /// Shapes a run of terminal text using `rustybuzz` (for ligatures when `config.font.ligatures`
    /// is enabled, or for runs with combining marks). Returns positioned atlas glyphs.
    pub fn shape_grid_run(&mut self, face_slot: usize, text: &str, size_px: f32) -> Vec<ShapedGlyph> {
        let size_q = quantize_size(size_px);
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, v: u64| {
            *h ^= v;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        mix(&mut h, face_slot as u64);
        mix(&mut h, size_q as u64);
        mix(&mut h, u64::from(self.ligatures));
        for &b in text.as_bytes() {
            mix(&mut h, u64::from(b));
        }
        if let Some(cached) = self.shape_cache.get(&h) {
            return cached.clone();
        }

        let face_idx = self.grid_faces[face_slot];
        let mut raw_glyphs: Vec<(u16, f32, f32, u32)> = Vec::new();
        let mut all_present = true;
        if let Some(rb_face) = self.faces[face_idx as usize].as_rustybuzz() {
            let upem = rb_face.units_per_em().max(1) as f32;
            let scale = size_px / upem;
            let mut buffer = rustybuzz::UnicodeBuffer::new();
            buffer.push_str(text);
            let features: &[rustybuzz::Feature] = if self.ligatures {
                &[]
            } else {
                &[
                    rustybuzz::Feature::new(rustybuzz::ttf_parser::Tag::from_bytes(b"calt"), 0, ..),
                    rustybuzz::Feature::new(rustybuzz::ttf_parser::Tag::from_bytes(b"liga"), 0, ..),
                ]
            };
            let output = rustybuzz::shape(&rb_face, features, buffer);
            let mut pen_x = 0.0f32;
            for (info, pos) in output.glyph_infos().iter().zip(output.glyph_positions()) {
                if info.glyph_id == 0 {
                    all_present = false;
                    break;
                }
                let x = pen_x + pos.x_offset as f32 * scale;
                let y = -(pos.y_offset as f32 * scale);
                raw_glyphs.push((info.glyph_id as u16, x, y, info.cluster));
                pen_x += pos.x_advance as f32 * scale;
            }
        } else {
            all_present = false;
        }

        let mut shaped = Vec::with_capacity(raw_glyphs.len().max(text.len()));
        if all_present {
            for (gid, x_px, y_px, cluster) in raw_glyphs {
                let glyph = self.rasterize(face_idx, gid, size_px, size_q);
                shaped.push(ShapedGlyph { glyph, x_px, y_px, cluster });
            }
        } else {
            // Fall back per character when the primary face lacks one or more codepoints.
            let cell_w = self.metrics.cell_w_px;
            let mut pen = 0.0f32;
            for (byte_i, ch) in text.char_indices() {
                let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                if ch != ' ' {
                    let glyph = self.char_glyph(face_slot, ch, size_px);
                    let x = if w == 0 { (pen - cell_w).max(0.0) } else { pen };
                    shaped.push(ShapedGlyph { glyph, x_px: x, y_px: 0.0, cluster: byte_i as u32 });
                }
                pen += cell_w * w as f32;
            }
        }

        if self.shape_cache.len() >= 1024 {
            self.shape_cache.clear();
        }
        self.shape_cache.insert(h, shaped.clone());
        shaped
    }

    /// Lays out UI chrome text (tab title, search input, tooltip, notice) in physical pixels.
    /// Returns `(glyphs, total_advance_px, ascent_px, line_height_px)`.
    pub fn layout_ui_text(&mut self, text: &str, size_logical: f32, scale: f32) -> (Vec<ShapedGlyph>, f32, f32, f32) {
        let size_px = (size_logical * scale.max(0.5)).clamp(6.0, 96.0);
        let size_q = quantize_size(size_px);
        let ui_idx = self.ui_face;
        let (ascent, height) = {
            let m = self.faces[ui_idx as usize].as_swash().metrics(&[]).scale(size_px);
            (m.ascent, (m.ascent + m.descent.abs()).ceil().max(1.0))
        };
        let mut out = Vec::with_capacity(text.len());
        let mut pen_x = 0.0f32;
        for (byte_i, ch) in text.char_indices() {
            let (face_idx, gid) = {
                let g = self.faces[ui_idx as usize].as_swash().charmap().map(ch);
                if g != 0 {
                    (ui_idx, g)
                } else if let Some(&Some(fb)) = self.fallback_cache.get(&(0, ch)) {
                    (fb, self.faces[fb as usize].as_swash().charmap().map(ch))
                } else {
                    let found = self.resolve_fallback_char(ch, 400, false);
                    self.fallback_cache.insert((0, ch), found);
                    match found {
                        Some(fb) => (fb, self.faces[fb as usize].as_swash().charmap().map(ch)),
                        None => (ui_idx, 0),
                    }
                }
            };
            let adv = if gid != 0 {
                self.faces[face_idx as usize].as_swash().glyph_metrics(&[]).scale(size_px).advance_width(gid)
            } else {
                size_px * 0.5
            };
            if ch != ' ' && gid != 0 {
                let glyph = self.rasterize(face_idx, gid, size_px, size_q);
                out.push(ShapedGlyph { glyph, x_px: pen_x, y_px: 0.0, cluster: byte_i as u32 });
            }
            pen_x += adv;
        }
        (out, pen_x, ascent, height)
    }

    /// Rasterizes `(face_idx, glyph_id)` at `size_px` into the monochrome or color atlas.
    fn rasterize(&mut self, face_idx: u16, glyph_id: u16, size_px: f32, size_q: u16) -> AtlasGlyph {
        let key = GlyphKey { face: face_idx, glyph_id, size_q };
        if let Some(&hit) = self.glyph_cache.get(&key) {
            return hit;
        }
        let face_entry = &self.faces[face_idx as usize];
        let font_ref = face_entry.as_swash();
        let mut builder = self.scale_ctx.builder(font_ref).size(size_px).hint(true);
        if face_entry.var_weight > 0.0 {
            builder = builder.variations(&[("wght", face_entry.var_weight)]);
        }
        let mut scaler = builder.build();
        let image = Render::new(&[
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
            Source::Bitmap(StrikeWith::BestFit),
        ])
        .format(Format::Alpha)
        .offset(Vector::ZERO)
        .render(&mut scaler, glyph_id);

        let Some(img) = image else {
            let empty = AtlasGlyph::default();
            self.glyph_cache.insert(key, empty);
            return empty;
        };

        let w = img.placement.width;
        let h = img.placement.height;
        if w == 0 || h == 0 {
            let empty = AtlasGlyph::default();
            self.glyph_cache.insert(key, empty);
            return empty;
        }
        let is_color = img.content == swash::scale::image::Content::Color;
        let data: Vec<u8> = if is_color {
            // Color glyphs arrive as straight or premultiplied RGBA; keep RGBA8.
            img.data
        } else if img.data.len() == (w * h) as usize {
            img.data
        } else {
            // Subpixel or RGBA mask fallback: take max channel as alpha.
            img.data.as_chunks::<4>().0.iter().map(|p| p[3]).collect()
        };

        let uv = {
            let atlas = if is_color { &mut self.color_atlas } else { &mut self.mono_atlas };
            match atlas.insert(w, h, &data) {
                Some(uv) => uv,
                None => {
                    // Atlas reached max dimension (2048x2048): clear and re-populate active glyphs.
                    atlas.clear();
                    self.glyph_cache.clear();
                    self.ascii_lut = [[None; ASCII_COUNT]; 4];
                    self.shape_cache.clear();
                    self.atlas_reset_gen = self.atlas_reset_gen.wrapping_add(1);
                    atlas.insert(w, h, &data).unwrap_or([0, 0, 0, 0])
                },
            }
        };
        let entry = AtlasGlyph { uv, left: img.placement.left as i16, top: img.placement.top as i16, is_color };
        self.glyph_cache.insert(key, entry);
        entry
    }

    fn resolve_and_load(&mut self, family: &str, css_weight: u16, italic: bool) -> Option<u16> {
        let (path, index, _matched_family) = Fontconfig::get()?.match_font(family, css_weight, italic, None)?;
        self.load_face(path, index, css_weight)
    }

    fn resolve_exact_and_load(&mut self, family: &str, css_weight: u16, italic: bool) -> Option<u16> {
        let (path, index, matched) = Fontconfig::get()?.match_font(family, css_weight, italic, None)?;
        let squash = |s: &str| s.to_lowercase().replace([' ', '-', '_'], "");
        if squash(&matched) != squash(family) {
            return None;
        }
        self.load_face(path, index, css_weight)
    }

    fn resolve_fallback_char(&mut self, ch: char, css_weight: u16, italic: bool) -> Option<u16> {
        let (path, index, _) = Fontconfig::get()?.match_font(&self.loaded_key.0, css_weight, italic, Some(ch))?;
        let idx = self.load_face(path, index, css_weight)?;
        let gid = self.faces[idx as usize].as_swash().charmap().map(ch);
        (gid != 0).then_some(idx)
    }

    fn load_face(&mut self, path: PathBuf, index: u32, css_weight: u16) -> Option<u16> {
        let cache_key = (path.clone(), index, css_weight);
        if let Some(&id) = self.face_cache.get(&cache_key) {
            return Some(id);
        }
        let bytes = if let Some(existing) = self.file_bytes.get(&path) {
            existing.clone()
        } else {
            let raw = Arc::new(std::fs::read(&path).ok()?);
            self.file_bytes.insert(path.clone(), raw.clone());
            raw
        };
        let font_ref = FontRef::from_index(&bytes, index as usize)?;
        let is_var = font_ref.variations().any(|v| v.tag() == swash::tag_from_bytes(b"wght"));
        let var_weight = if is_var { f32::from(css_weight) } else { 0.0 };
        let id = u16::try_from(self.faces.len()).ok()?;
        self.faces.push(LoadedFace {
            offset: font_ref.offset,
            index,
            key: font_ref.key,
            data: bytes,
            path,
            var_weight,
        });
        self.face_cache.insert(cache_key, id);
        Some(id)
    }
}

#[inline]
fn quantize_size(px: f32) -> u16 {
    (px * 4.0).round().clamp(1.0, f32::from(u16::MAX)) as u16
}

/// Fast heuristic for whether a same-style ASCII run could form a programming font ligature
/// (adjacent punctuation like `->`/`!=`/`::`, `www`, `0x`, `fi`/`fl`, or bracketed tags like `[ ]`).
#[inline]
pub fn may_have_ligature(bytes: &[u8]) -> bool {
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

/// Maps CSS weight `100..=900` to Fontconfig `FC_WEIGHT_*`.
fn css_to_fc_weight(w: u16) -> libc::c_int {
    match w {
        0..=149 => 0,     // THIN
        150..=249 => 40,  // EXTRALIGHT
        250..=349 => 50,  // LIGHT
        350..=449 => 80,  // REGULAR
        450..=549 => 100, // MEDIUM
        550..=649 => 180, // SEMIBOLD
        650..=749 => 200, // BOLD
        750..=849 => 205, // EXTRABOLD
        _ => 210,         // BLACK
    }
}

/// Dynamically loaded subset of `libfontconfig.so.1` for direct file resolution without scanning all system fonts.
struct Fontconfig {
    pattern_create: unsafe extern "C" fn() -> *mut libc::c_void,
    pattern_add_string: unsafe extern "C" fn(*mut libc::c_void, *const libc::c_char, *const u8) -> libc::c_int,
    pattern_add_integer: unsafe extern "C" fn(*mut libc::c_void, *const libc::c_char, libc::c_int) -> libc::c_int,
    pattern_add_charset:
        unsafe extern "C" fn(*mut libc::c_void, *const libc::c_char, *const libc::c_void) -> libc::c_int,
    charset_create: unsafe extern "C" fn() -> *mut libc::c_void,
    charset_add_char: unsafe extern "C" fn(*mut libc::c_void, u32) -> libc::c_int,
    charset_destroy: unsafe extern "C" fn(*mut libc::c_void),
    config_substitute: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, libc::c_int) -> libc::c_int,
    default_substitute: unsafe extern "C" fn(*mut libc::c_void),
    font_match: unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, *mut libc::c_int) -> *mut libc::c_void,
    pattern_get_string:
        unsafe extern "C" fn(*const libc::c_void, *const libc::c_char, libc::c_int, *mut *const u8) -> libc::c_int,
    pattern_get_integer:
        unsafe extern "C" fn(*const libc::c_void, *const libc::c_char, libc::c_int, *mut libc::c_int) -> libc::c_int,
    pattern_destroy: unsafe extern "C" fn(*mut libc::c_void),
}

// SAFETY: Fontconfig operates on shared immutable config after `FcInit()` and thread-local patterns.
unsafe impl Send for Fontconfig {}
unsafe impl Sync for Fontconfig {}

impl Fontconfig {
    fn get() -> Option<&'static Self> {
        static FC: OnceLock<Option<Fontconfig>> = OnceLock::new();
        FC.get_or_init(|| unsafe {
            let handle = libc::dlopen(c"libfontconfig.so.1".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if handle.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let ptr = libc::dlsym(handle, $name.as_ptr());
                    if ptr.is_null() {
                        return None;
                    }
                    std::mem::transmute::<*mut libc::c_void, $ty>(ptr)
                }};
            }
            let fc_init = sym!(c"FcInit", unsafe extern "C" fn() -> libc::c_int);
            if fc_init() == 0 {
                return None;
            }
            Some(Fontconfig {
                pattern_create: sym!(c"FcPatternCreate", unsafe extern "C" fn() -> *mut libc::c_void),
                pattern_add_string: sym!(
                    c"FcPatternAddString",
                    unsafe extern "C" fn(*mut libc::c_void, *const libc::c_char, *const u8) -> libc::c_int
                ),
                pattern_add_integer: sym!(
                    c"FcPatternAddInteger",
                    unsafe extern "C" fn(*mut libc::c_void, *const libc::c_char, libc::c_int) -> libc::c_int
                ),
                pattern_add_charset: sym!(
                    c"FcPatternAddCharSet",
                    unsafe extern "C" fn(*mut libc::c_void, *const libc::c_char, *const libc::c_void) -> libc::c_int
                ),
                charset_create: sym!(c"FcCharSetCreate", unsafe extern "C" fn() -> *mut libc::c_void),
                charset_add_char: sym!(
                    c"FcCharSetAddChar",
                    unsafe extern "C" fn(*mut libc::c_void, u32) -> libc::c_int
                ),
                charset_destroy: sym!(c"FcCharSetDestroy", unsafe extern "C" fn(*mut libc::c_void)),
                config_substitute: sym!(
                    c"FcConfigSubstitute",
                    unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, libc::c_int) -> libc::c_int
                ),
                default_substitute: sym!(c"FcDefaultSubstitute", unsafe extern "C" fn(*mut libc::c_void)),
                font_match: sym!(
                    c"FcFontMatch",
                    unsafe extern "C" fn(*mut libc::c_void, *mut libc::c_void, *mut libc::c_int) -> *mut libc::c_void
                ),
                pattern_get_string: sym!(
                    c"FcPatternGetString",
                    unsafe extern "C" fn(
                        *const libc::c_void,
                        *const libc::c_char,
                        libc::c_int,
                        *mut *const u8,
                    ) -> libc::c_int
                ),
                pattern_get_integer: sym!(
                    c"FcPatternGetInteger",
                    unsafe extern "C" fn(
                        *const libc::c_void,
                        *const libc::c_char,
                        libc::c_int,
                        *mut libc::c_int,
                    ) -> libc::c_int
                ),
                pattern_destroy: sym!(c"FcPatternDestroy", unsafe extern "C" fn(*mut libc::c_void)),
            })
        })
        .as_ref()
    }

    fn match_font(
        &self,
        family: &str,
        css_weight: u16,
        italic: bool,
        required_char: Option<char>,
    ) -> Option<(PathBuf, u32, String)> {
        const FC_MATCH_PATTERN: libc::c_int = 0;
        const FC_RESULT_MATCH: libc::c_int = 0;
        const FC_SLANT_ROMAN: libc::c_int = 0;
        const FC_SLANT_ITALIC: libc::c_int = 100;

        let c_family = CString::new(family).ok()?;
        unsafe {
            let pat = (self.pattern_create)();
            if pat.is_null() {
                return None;
            }
            (self.pattern_add_string)(pat, c"family".as_ptr(), c_family.as_ptr().cast());
            (self.pattern_add_integer)(pat, c"weight".as_ptr(), css_to_fc_weight(css_weight));
            (self.pattern_add_integer)(pat, c"slant".as_ptr(), if italic { FC_SLANT_ITALIC } else { FC_SLANT_ROMAN });
            if let Some(ch) = required_char {
                let cs = (self.charset_create)();
                if !cs.is_null() {
                    (self.charset_add_char)(cs, ch as u32);
                    (self.pattern_add_charset)(pat, c"charset".as_ptr(), cs);
                    (self.charset_destroy)(cs);
                }
            }
            (self.config_substitute)(std::ptr::null_mut(), pat, FC_MATCH_PATTERN);
            (self.default_substitute)(pat);
            let mut result: libc::c_int = 0;
            let matched = (self.font_match)(std::ptr::null_mut(), pat, &mut result);
            (self.pattern_destroy)(pat);
            if matched.is_null() {
                return None;
            }
            let mut file_ptr: *const u8 = std::ptr::null();
            let mut fam_ptr: *const u8 = std::ptr::null();
            let mut index: libc::c_int = 0;
            let ok_file = (self.pattern_get_string)(matched, c"file".as_ptr(), 0, &mut file_ptr) == FC_RESULT_MATCH
                && !file_ptr.is_null();
            let _ = (self.pattern_get_integer)(matched, c"index".as_ptr(), 0, &mut index);
            let matched_family = if (self.pattern_get_string)(matched, c"family".as_ptr(), 0, &mut fam_ptr)
                == FC_RESULT_MATCH
                && !fam_ptr.is_null()
            {
                CStr::from_ptr(fam_ptr.cast())
                    .to_string_lossy()
                    .split(',')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            } else {
                String::new()
            };
            let path = ok_file.then(|| {
                use std::os::unix::ffi::OsStrExt;
                let bytes = CStr::from_ptr(file_ptr.cast()).to_bytes();
                PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
            });
            (self.pattern_destroy)(matched);
            path.map(|p| (p, index.max(0) as u32, matched_family))
        }
    }
}
