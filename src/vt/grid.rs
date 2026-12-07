//! Ring-buffer terminal grid with lazy scrollback growth, sparse `RowExtra` side tables,
//! first-class inline OSC 133 marks, interned OSC 8 hyperlinks, and reflowing resize.

use std::sync::Arc;

use rustc_hash::FxHashMap;

use super::cell::{Cell, Column, Flags, Hyperlink, ImageCell, Line, PackedColor, Point, extra_flag, mark_raw};

/// Sparse per-row metadata allocated only when a row holds hyperlinks, Kitty images,
/// combining characters, custom underline colors, or marks from more than one command.
#[derive(Clone, Debug, Default)]
pub struct RowExtra {
    pub hyperlinks: Vec<(u16, u32)>,
    pub images: Vec<(u16, ImageCell)>,
    pub zerowidth: Vec<(u16, Vec<char>)>,
    pub underline_colors: Vec<(u16, PackedColor)>,
    pub mixed_marks: Vec<(u16, u32)>,
}

impl RowExtra {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.hyperlinks.is_empty()
            && self.images.is_empty()
            && self.zerowidth.is_empty()
            && self.underline_colors.is_empty()
            && self.mixed_marks.is_empty()
    }

    #[inline]
    fn set_kv<V: Copy>(list: &mut Vec<(u16, V)>, col: u16, val: V) {
        if let Some(entry) = list.iter_mut().find(|(c, _)| *c == col) {
            entry.1 = val;
        } else {
            list.push((col, val));
        }
    }

    #[inline]
    fn remove_kv<V>(list: &mut Vec<(u16, V)>, col: u16) {
        if let Some(pos) = list.iter().position(|(c, _)| *c == col) {
            list.swap_remove(pos);
        }
    }

    #[inline]
    fn get_kv<V: Copy>(list: &[(u16, V)], col: u16) -> Option<V> {
        list.iter().find(|(c, _)| *c == col).map(|&(_, v)| v)
    }

    fn clear_range(&mut self, start: u16, end: u16) {
        let keep = |c: u16| c < start || c >= end;
        self.hyperlinks.retain(|&(c, _)| keep(c));
        self.images.retain(|&(c, _)| keep(c));
        self.zerowidth.retain(|(c, _)| keep(*c));
        self.underline_colors.retain(|&(c, _)| keep(c));
        self.mixed_marks.retain(|&(c, _)| keep(c));
    }

    fn shift_right(&mut self, from: u16, by: u16, cols: u16) {
        let shift = |c: &mut u16| -> bool {
            if *c >= from {
                let next = c.saturating_add(by);
                if next >= cols {
                    return false;
                }
                *c = next;
            }
            true
        };
        self.hyperlinks.retain_mut(|(c, _)| shift(c));
        self.images.retain_mut(|(c, _)| shift(c));
        self.zerowidth.retain_mut(|(c, _)| shift(c));
        self.underline_colors.retain_mut(|(c, _)| shift(c));
        self.mixed_marks.retain_mut(|(c, _)| shift(c));
    }

    fn shift_left(&mut self, from: u16, by: u16) {
        let end = from.saturating_add(by);
        let shift = |c: &mut u16| -> bool {
            if *c >= from && *c < end {
                return false;
            }
            if *c >= end {
                *c -= by;
            }
            true
        };
        self.hyperlinks.retain_mut(|(c, _)| shift(c));
        self.images.retain_mut(|(c, _)| shift(c));
        self.zerowidth.retain_mut(|(c, _)| shift(c));
        self.underline_colors.retain_mut(|(c, _)| shift(c));
        self.mixed_marks.retain_mut(|(c, _)| shift(c));
    }
}

/// One row of terminal cells plus fast O(1) dirty and OSC 133 mark summaries.
#[derive(Clone, Debug)]
pub struct Row {
    pub cells: Vec<Cell>,
    /// True whenever the GPU cell SSBO needs this visible row rewritten.
    pub dirty: bool,
    /// Upper bound (exclusive) of potentially non-blank columns, for fast clears and scans.
    pub occ: u16,
    /// Dominant OSC 133 command id on this row (`0` when unmarked).
    pub mark_id: u32,
    /// Bitmask of `mark_raw::BIT_*` kinds present on this row.
    pub mark_mask: u8,
    /// True when the row contains any non-ASCII cell, enabling fast-path GPU packing.
    pub has_non_ascii: bool,
    pub extra: Option<Box<RowExtra>>,
}

impl Row {
    pub fn new(cols: usize) -> Self {
        Self {
            cells: vec![Cell::BLANK; cols],
            dirty: true,
            occ: 0,
            mark_id: 0,
            mark_mask: 0,
            has_non_ascii: false,
            extra: None,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    #[inline]
    pub fn is_wrapped(&self) -> bool {
        self.cells.last().is_some_and(|c| c.flags.contains(Flags::WRAPLINE))
    }

    #[inline]
    pub fn is_clear(&self) -> bool {
        let n = (self.occ as usize).min(self.cells.len());
        self.cells[..n].iter().all(|c| c.is_empty_for_clear())
    }

    #[inline]
    pub fn reset(&mut self, bg: PackedColor) {
        let blank = Cell { bg, ..Cell::BLANK };
        if bg.is_default_bg() {
            let n = (self.occ as usize).min(self.cells.len());
            self.cells[..n].fill(blank);
            self.occ = 0;
        } else {
            self.cells.fill(blank);
            self.occ = self.cells.len() as u16;
        }
        self.mark_id = 0;
        self.mark_mask = 0;
        self.has_non_ascii = false;
        self.extra = None;
        self.dirty = true;
    }

    pub fn clear_range(&mut self, start: usize, end: usize, bg: PackedColor) {
        let end = end.min(self.cells.len());
        if start >= end {
            return;
        }
        let blank = Cell { bg, ..Cell::BLANK };
        let had_marks = self.mark_mask != 0;
        self.cells[start..end].fill(blank);
        if let Some(extra) = self.extra.as_mut() {
            extra.clear_range(start as u16, end as u16);
            if extra.is_empty() {
                self.extra = None;
            }
        }
        if !bg.is_default_bg() {
            self.occ = self.occ.max(end as u16);
        } else if end >= self.occ as usize {
            self.occ = start.min(self.occ as usize) as u16;
        }
        if had_marks {
            self.recompute_mark_summary();
        }
        self.dirty = true;
    }

    #[inline]
    pub fn extra_mut(&mut self) -> &mut RowExtra {
        self.extra.get_or_insert_with(|| Box::new(RowExtra::default()))
    }

    #[inline]
    pub fn prune_extra(&mut self) {
        if self.extra.as_ref().is_some_and(|e| e.is_empty()) {
            self.extra = None;
        }
    }

    #[inline]
    pub fn clear_cell_extra(&mut self, col: usize) {
        let flags = self.cells[col].extra_flags;
        if flags == 0 {
            return;
        }
        self.cells[col].extra_flags = 0;
        if let Some(extra) = self.extra.as_mut() {
            let c = col as u16;
            if flags & extra_flag::HYPERLINK != 0 {
                RowExtra::remove_kv(&mut extra.hyperlinks, c);
            }
            if flags & extra_flag::IMAGE != 0 {
                RowExtra::remove_kv(&mut extra.images, c);
            }
            if flags & extra_flag::ZEROWIDTH != 0 {
                RowExtra::remove_kv(&mut extra.zerowidth, c);
            }
            if flags & extra_flag::UNDERLINE_COLOR != 0 {
                RowExtra::remove_kv(&mut extra.underline_colors, c);
            }
            if flags & extra_flag::MIXED_MARK != 0 {
                RowExtra::remove_kv(&mut extra.mixed_marks, c);
            }
            if extra.is_empty() {
                self.extra = None;
            }
        }
    }

    #[inline]
    pub fn hyperlink_id(&self, col: usize) -> Option<u32> {
        if self.cells[col].extra_flags & extra_flag::HYPERLINK == 0 {
            return None;
        }
        RowExtra::get_kv(&self.extra.as_ref()?.hyperlinks, col as u16)
    }

    #[inline]
    pub fn set_hyperlink_id(&mut self, col: usize, id: Option<u32>) {
        match id {
            Some(id) => {
                self.cells[col].extra_flags |= extra_flag::HYPERLINK;
                RowExtra::set_kv(&mut self.extra_mut().hyperlinks, col as u16, id);
            },
            None if self.cells[col].extra_flags & extra_flag::HYPERLINK != 0 => {
                self.cells[col].extra_flags &= !extra_flag::HYPERLINK;
                if let Some(extra) = self.extra.as_mut() {
                    RowExtra::remove_kv(&mut extra.hyperlinks, col as u16);
                }
                self.prune_extra();
            },
            None => {},
        }
    }

    #[inline]
    pub fn image_at(&self, col: usize) -> Option<ImageCell> {
        if self.cells[col].extra_flags & extra_flag::IMAGE == 0 {
            return None;
        }
        RowExtra::get_kv(&self.extra.as_ref()?.images, col as u16)
    }

    #[inline]
    pub fn set_image(&mut self, col: usize, img: Option<ImageCell>) {
        match img {
            Some(img) => {
                self.cells[col].extra_flags |= extra_flag::IMAGE;
                RowExtra::set_kv(&mut self.extra_mut().images, col as u16, img);
                self.occ = self.occ.max((col + 1) as u16);
                self.dirty = true;
            },
            None if self.cells[col].extra_flags & extra_flag::IMAGE != 0 => {
                self.cells[col].extra_flags &= !extra_flag::IMAGE;
                if let Some(extra) = self.extra.as_mut() {
                    RowExtra::remove_kv(&mut extra.images, col as u16);
                }
                self.prune_extra();
                self.dirty = true;
            },
            None => {},
        }
    }

    #[inline]
    pub fn zerowidth(&self, col: usize) -> Option<&[char]> {
        if self.cells[col].extra_flags & extra_flag::ZEROWIDTH == 0 {
            return None;
        }
        let extra = self.extra.as_ref()?;
        extra.zerowidth.iter().find(|(c, _)| *c == col as u16).map(|(_, v)| v.as_slice())
    }

    pub fn push_zerowidth(&mut self, col: usize, ch: char) {
        self.cells[col].extra_flags |= extra_flag::ZEROWIDTH;
        self.has_non_ascii = true;
        let list = &mut self.extra_mut().zerowidth;
        if let Some((_, chars)) = list.iter_mut().find(|(c, _)| *c == col as u16) {
            if chars.len() < 8 {
                chars.push(ch);
            }
        } else {
            list.push((col as u16, vec![ch]));
        }
        self.dirty = true;
    }

    #[inline]
    pub fn underline_color(&self, col: usize) -> Option<PackedColor> {
        if self.cells[col].extra_flags & extra_flag::UNDERLINE_COLOR == 0 {
            return None;
        }
        RowExtra::get_kv(&self.extra.as_ref()?.underline_colors, col as u16)
    }

    #[inline]
    pub fn set_underline_color(&mut self, col: usize, color: Option<PackedColor>) {
        match color {
            Some(color) => {
                self.cells[col].extra_flags |= extra_flag::UNDERLINE_COLOR;
                RowExtra::set_kv(&mut self.extra_mut().underline_colors, col as u16, color);
            },
            None if self.cells[col].extra_flags & extra_flag::UNDERLINE_COLOR != 0 => {
                self.cells[col].extra_flags &= !extra_flag::UNDERLINE_COLOR;
                if let Some(extra) = self.extra.as_mut() {
                    RowExtra::remove_kv(&mut extra.underline_colors, col as u16);
                }
                self.prune_extra();
            },
            None => {},
        }
    }

    /// Reads the inline OSC 133 `(command_id, raw_part)` of `col`, if marked.
    #[inline]
    pub fn cell_mark(&self, col: usize) -> Option<(u32, u8)> {
        let cell = self.cells[col];
        if cell.mark_part == mark_raw::NONE {
            return None;
        }
        if cell.extra_flags & extra_flag::MIXED_MARK == 0 {
            return Some((self.mark_id, cell.mark_part));
        }
        let id = self.extra.as_ref().and_then(|e| RowExtra::get_kv(&e.mixed_marks, col as u16)).unwrap_or(self.mark_id);
        Some((id, cell.mark_part))
    }

    /// Sets or clears the inline OSC 133 mark on `col`.
    #[inline]
    pub fn set_cell_mark(&mut self, col: usize, mark: Option<(u32, u8)>) {
        match mark {
            Some((id, part)) => {
                debug_assert!(part != mark_raw::NONE);
                if self.mark_mask == 0 || self.mark_id == id {
                    self.mark_id = id;
                    self.mark_mask |= 1 << part;
                    if self.cells[col].extra_flags & extra_flag::MIXED_MARK != 0 {
                        self.cells[col].extra_flags &= !extra_flag::MIXED_MARK;
                        if let Some(extra) = self.extra.as_mut() {
                            RowExtra::remove_kv(&mut extra.mixed_marks, col as u16);
                        }
                        self.prune_extra();
                    }
                    self.cells[col].mark_part = part;
                } else {
                    self.cells[col].mark_part = part;
                    self.cells[col].extra_flags |= extra_flag::MIXED_MARK;
                    self.mark_mask |= (1 << part) | mark_raw::BIT_MIXED;
                    RowExtra::set_kv(&mut self.extra_mut().mixed_marks, col as u16, id);
                }
            },
            None => {
                if self.cells[col].mark_part == mark_raw::NONE {
                    return;
                }
                self.cells[col].mark_part = mark_raw::NONE;
                if self.cells[col].extra_flags & extra_flag::MIXED_MARK != 0 {
                    self.cells[col].extra_flags &= !extra_flag::MIXED_MARK;
                    if let Some(extra) = self.extra.as_mut() {
                        RowExtra::remove_kv(&mut extra.mixed_marks, col as u16);
                    }
                    self.prune_extra();
                }
            },
        }
    }

    /// Recomputes `mark_id` and `mark_mask` accurately after erasing or rewriting mixed marks.
    pub fn recompute_mark_summary(&mut self) {
        let mut mask = 0u8;
        let mut first_id: Option<u32> = None;
        let mut mixed = false;
        let prev_id = self.mark_id;
        for (col, cell) in self.cells.iter().enumerate() {
            if cell.mark_part == mark_raw::NONE {
                continue;
            }
            let id = if cell.extra_flags & extra_flag::MIXED_MARK != 0 {
                self.extra.as_ref().and_then(|e| RowExtra::get_kv(&e.mixed_marks, col as u16)).unwrap_or(prev_id)
            } else {
                prev_id
            };
            match first_id {
                None => first_id = Some(id),
                Some(first) if first != id => mixed = true,
                Some(_) => {},
            }
            mask |= 1 << cell.mark_part;
        }
        let Some(first_id) = first_id else {
            self.mark_id = 0;
            self.mark_mask = 0;
            if let Some(extra) = self.extra.as_mut() {
                extra.mixed_marks.clear();
            }
            self.prune_extra();
            return;
        };
        if !mixed {
            self.mark_id = first_id;
            self.mark_mask = mask;
            if let Some(extra) = self.extra.as_mut()
                && !extra.mixed_marks.is_empty()
            {
                for &(c, _) in &extra.mixed_marks {
                    if let Some(cell) = self.cells.get_mut(c as usize) {
                        cell.extra_flags &= !extra_flag::MIXED_MARK;
                    }
                }
                extra.mixed_marks.clear();
            }
            self.prune_extra();
            return;
        }
        // Keep `prev_id` if still present so untouched non-mixed cells remain valid.
        self.mark_mask = mask | mark_raw::BIT_MIXED;
    }

    pub fn insert_blank(&mut self, col: usize, count: usize, bg: PackedColor) {
        let len = self.cells.len();
        if col >= len || count == 0 {
            return;
        }
        let count = count.min(len - col);
        self.cells.copy_within(col..len - count, col + count);
        let blank = Cell { bg, ..Cell::BLANK };
        self.cells[col..col + count].fill(blank);
        if let Some(extra) = self.extra.as_mut() {
            extra.shift_right(col as u16, count as u16, len as u16);
            if extra.is_empty() {
                self.extra = None;
            }
        }
        self.occ = ((self.occ as usize + count).min(len)) as u16;
        if !bg.is_default_bg() {
            self.occ = len as u16;
        }
        if self.mark_mask != 0 {
            self.recompute_mark_summary();
        }
        self.dirty = true;
    }

    pub fn delete_chars(&mut self, col: usize, count: usize, bg: PackedColor) {
        let len = self.cells.len();
        if col >= len || count == 0 {
            return;
        }
        let count = count.min(len - col);
        self.cells.copy_within(col + count..len, col);
        let blank = Cell { bg, ..Cell::BLANK };
        self.cells[len - count..len].fill(blank);
        if let Some(extra) = self.extra.as_mut() {
            extra.shift_left(col as u16, count as u16);
            if extra.is_empty() {
                self.extra = None;
            }
        }
        if bg.is_default_bg() {
            self.occ = self.occ.saturating_sub(count as u16);
        } else {
            self.occ = len as u16;
        }
        if self.mark_mask != 0 {
            self.recompute_mark_summary();
        }
        self.dirty = true;
    }
}

/// Interned OSC 8 hyperlink pool: identical URIs share one `u32` ID instead of per-cell `Arc`s.
#[derive(Default)]
pub struct HyperlinkTable {
    entries: Vec<Arc<Hyperlink>>,
    by_key: FxHashMap<(Option<String>, String), u32>,
}

impl HyperlinkTable {
    /// Interns `(id, uri)` and returns a 1-based handle.
    pub fn intern(&mut self, id: Option<String>, uri: String) -> u32 {
        let key = (id, uri);
        if let Some(&handle) = self.by_key.get(&key) {
            return handle;
        }
        let entry = Arc::new(Hyperlink { id: key.0.clone(), uri: key.1.clone() });
        let handle = (self.entries.len() + 1) as u32;
        self.entries.push(entry);
        self.by_key.insert(key, handle);
        handle
    }

    #[inline]
    pub fn get(&self, handle: u32) -> Option<&Arc<Hyperlink>> {
        handle.checked_sub(1).and_then(|i| self.entries.get(i as usize))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Reclaims unreachable hyperlink entries once the table grows large.
    pub fn gc(&mut self, grid: &mut Grid, active_id: &mut Option<u32>) {
        let mut remap = vec![0u32; self.entries.len() + 1];
        let mut next_entries = Vec::new();
        let mut next_map = FxHashMap::default();
        let mut touch = |old: u32| -> u32 {
            let idx = old as usize;
            if idx == 0 || idx > self.entries.len() {
                return 0;
            }
            if remap[idx] != 0 {
                return remap[idx];
            }
            let entry = self.entries[idx - 1].clone();
            let new_id = (next_entries.len() + 1) as u32;
            next_map.insert((entry.id.clone(), entry.uri.clone()), new_id);
            next_entries.push(entry);
            remap[idx] = new_id;
            new_id
        };
        if let Some(id) = *active_id {
            let mapped = touch(id);
            *active_id = (mapped != 0).then_some(mapped);
        }
        for row in grid.all_rows_mut() {
            if let Some(extra) = row.extra.as_mut() {
                for &mut (_, ref mut hid) in &mut extra.hyperlinks {
                    *hid = touch(*hid);
                }
                extra.hyperlinks.retain(|&(_, hid)| hid != 0);
            }
        }
        self.entries = next_entries;
        self.by_key = next_map;
    }
}

/// Ring-buffer grid holding `history_len` scrollback lines above `screen_lines` active rows.
///
/// Storage grows lazily up to `max_scrollback + screen_lines` so freshly opened tabs stay tiny,
/// then rotates in-place with zero heap allocation per scrolled line.
pub struct Grid {
    rows: Vec<Row>,
    /// Index in `rows` corresponding to screen line `0`.
    zero: usize,
    screen_lines: usize,
    cols: usize,
    history_len: usize,
    max_scrollback: usize,
    display_offset: usize,
    /// Total lines pushed into scrollback (monotonic, useful for tracking search/command shift).
    pub total_scrolled: u64,
    /// When set, every visible row must be re-uploaded to the GPU SSBO (avoids O(rows) work per scroll).
    pub all_dirty: bool,
}

impl Grid {
    pub fn new(rows: usize, cols: usize, max_scrollback: usize) -> Self {
        let screen_lines = rows.max(1);
        let cols = cols.max(1);
        let storage = (0..screen_lines).map(|_| Row::new(cols)).collect();
        Self {
            rows: storage,
            zero: 0,
            screen_lines,
            cols,
            history_len: 0,
            max_scrollback,
            display_offset: 0,
            total_scrolled: 0,
            all_dirty: true,
        }
    }

    #[inline]
    pub fn columns(&self) -> usize {
        self.cols
    }

    #[inline]
    pub fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    #[inline]
    pub fn history_size(&self) -> usize {
        self.history_len
    }

    #[allow(dead_code)]
    #[inline]
    pub fn total_lines(&self) -> usize {
        self.history_len + self.screen_lines
    }

    #[inline]
    pub fn topmost_line(&self) -> Line {
        Line(-(self.history_len as i32))
    }

    #[inline]
    pub fn bottommost_line(&self) -> Line {
        Line(self.screen_lines as i32 - 1)
    }

    #[inline]
    pub fn display_offset(&self) -> usize {
        self.display_offset
    }

    pub fn set_display_offset(&mut self, offset: usize) {
        let clamped = offset.min(self.history_len);
        if clamped != self.display_offset {
            self.display_offset = clamped;
            self.mark_all_dirty();
        }
    }

    pub fn set_max_scrollback(&mut self, limit: usize) {
        self.max_scrollback = limit;
        if self.history_len > limit {
            self.history_len = limit;
            self.display_offset = self.display_offset.min(self.history_len);
        }
    }

    #[inline]
    fn phys_index(&self, line: Line) -> usize {
        let len = self.rows.len() as isize;
        let idx = self.zero as isize + line.0 as isize;
        if idx >= 0 && idx < len {
            idx as usize
        } else if idx < 0 && idx + len >= 0 {
            (idx + len) as usize
        } else if idx >= len && idx - len < len {
            (idx - len) as usize
        } else {
            idx.rem_euclid(len) as usize
        }
    }

    #[inline]
    pub fn row(&self, line: Line) -> &Row {
        let idx = self.phys_index(line);
        &self.rows[idx]
    }

    #[inline]
    pub fn row_mut(&mut self, line: Line) -> &mut Row {
        let idx = self.phys_index(line);
        &mut self.rows[idx]
    }

    #[inline]
    pub fn get_row(&self, line: Line) -> Option<&Row> {
        if line.0 < -(self.history_len as i32) || line.0 >= self.screen_lines as i32 {
            return None;
        }
        Some(self.row(line))
    }

    pub fn all_rows_mut(&mut self) -> impl Iterator<Item = &mut Row> {
        self.rows.iter_mut()
    }

    #[inline]
    pub fn mark_all_dirty(&mut self) {
        self.all_dirty = true;
    }

    pub fn take_all_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.all_dirty, false)
    }

    pub fn clear_history(&mut self) {
        self.history_len = 0;
        self.display_offset = 0;
        self.mark_all_dirty();
    }

    /// Scrolls the range `top..bottom` (0-based screen line indices, `bottom` exclusive) up by `count` lines.
    /// When `top == 0 && bottom == screen_lines`, lines rotate into scrollback in O(1).
    pub fn scroll_up(&mut self, top: usize, bottom: usize, count: usize, bg: PackedColor) {
        let bottom = bottom.min(self.screen_lines);
        if top >= bottom || count == 0 {
            return;
        }
        let region = bottom - top;
        let count = count.min(region);

        if top == 0 && bottom == self.screen_lines {
            let cap = self.max_scrollback + self.screen_lines;
            for _ in 0..count {
                if self.max_scrollback == 0 {
                    // No scrollback: rotate the existing screen buffer in place.
                    let recycle = self.zero;
                    let next = self.zero + 1;
                    self.zero = if next == self.rows.len() { 0 } else { next };
                    self.rows[recycle].reset(bg);
                } else if self.history_len < self.max_scrollback && self.rows.len() < cap {
                    // Grow ring capacity in chunks (doubling up to `cap`) to avoid frequent moves.
                    let target = (self.rows.len() * 2).min(cap).max(self.rows.len() + 1);
                    self.grow_ring(target);
                    let next = self.zero + 1;
                    self.zero = if next == self.rows.len() { 0 } else { next };
                    self.history_len += 1;
                    let bottom_idx = self.phys_index(Line(self.screen_lines as i32 - 1));
                    self.rows[bottom_idx].reset(bg);
                } else {
                    let next = self.zero + 1;
                    self.zero = if next == self.rows.len() { 0 } else { next };
                    if self.history_len < self.max_scrollback {
                        self.history_len += 1;
                    }
                    let bottom_idx = self.phys_index(Line(self.screen_lines as i32 - 1));
                    self.rows[bottom_idx].reset(bg);
                }
                self.total_scrolled = self.total_scrolled.wrapping_add(1);
                if self.display_offset > 0 {
                    self.display_offset = (self.display_offset + 1).min(self.history_len);
                }
            }
            // All visible rows shifted upward by `count`.
            self.mark_all_dirty();
            return;
        }

        // Sub-region scroll (e.g. DECSTBM inside vim/tmux/less): swap rows in place.
        for _ in 0..count {
            for r in top..bottom - 1 {
                let a = self.phys_index(Line(r as i32));
                let b = self.phys_index(Line((r + 1) as i32));
                self.rows.swap(a, b);
                self.rows[a].dirty = true;
            }
            let last = self.phys_index(Line((bottom - 1) as i32));
            self.rows[last].reset(bg);
        }
    }

    /// Scrolls the range `top..bottom` (0-based screen indices, `bottom` exclusive) down by `count` lines.
    pub fn scroll_down(&mut self, top: usize, bottom: usize, count: usize, bg: PackedColor) {
        let bottom = bottom.min(self.screen_lines);
        if top >= bottom || count == 0 {
            return;
        }
        let count = count.min(bottom - top);
        for _ in 0..count {
            for r in (top + 1..bottom).rev() {
                let a = self.phys_index(Line(r as i32));
                let b = self.phys_index(Line((r - 1) as i32));
                self.rows.swap(a, b);
                self.rows[a].dirty = true;
            }
            let first = self.phys_index(Line(top as i32));
            self.rows[first].reset(bg);
        }
    }

    fn grow_ring(&mut self, new_cap: usize) {
        debug_assert!(new_cap > self.rows.len());
        let total = self.history_len + self.screen_lines;
        let old_len = self.rows.len();
        let oldest = (self.zero as isize - self.history_len as isize).rem_euclid(old_len as isize) as usize;
        // Linearize active rows starting at index 0, with history before screen.
        self.rows.rotate_left(oldest);
        self.rows.truncate(total);
        self.rows.reserve_exact(new_cap - total);
        while self.rows.len() < new_cap {
            self.rows.push(Row::new(self.cols));
        }
        self.zero = self.history_len;
    }

    /// Resizes the grid to `(new_lines, new_cols)`. When `reflow` is true (primary screen),
    /// soft-wrapped logical lines rewrap cleanly while preserving cursor, marks, hyperlinks,
    /// images, combining marks, and underline colors.
    pub fn resize(&mut self, new_lines: usize, new_cols: usize, reflow: bool, cursor: &mut Point) {
        let new_lines = new_lines.max(1);
        let new_cols = new_cols.max(1);
        if new_lines == self.screen_lines && new_cols == self.cols {
            return;
        }

        if !reflow {
            self.resize_no_reflow(new_lines, new_cols, cursor);
            return;
        }

        // Extract active rows oldest -> newest.
        let total = self.history_len + self.screen_lines;
        let mut linear = Vec::with_capacity(total);
        for i in 0..total {
            let line = Line(i as i32 - self.history_len as i32);
            let idx = self.phys_index(line);
            let row = std::mem::replace(
                &mut self.rows[idx],
                Row {
                    cells: Vec::new(),
                    dirty: false,
                    occ: 0,
                    mark_id: 0,
                    mark_mask: 0,
                    has_non_ascii: false,
                    extra: None,
                },
            );
            linear.push(row);
        }

        // When shrinking height, drop trailing blank screen lines below the cursor first
        // (matching Alacritty/VTE); preserve remaining blank screen rows so narrowing width
        // pushes wrapped lines into scrollback and leaves the cursor row anchored for shells.
        let cursor_abs_row =
            (cursor.line.0 + self.history_len as i32).clamp(0, total.saturating_sub(1) as i32) as usize;
        let mut cursor_abs_col = cursor.column.0.min(self.cols.saturating_sub(1));
        let mut drop_blank = self.screen_lines.saturating_sub(new_lines);
        while drop_blank > 0
            && linear.len() > cursor_abs_row + 1
            && linear.last().is_some_and(|r| r.is_clear() && r.mark_mask == 0)
        {
            linear.pop();
            drop_blank -= 1;
        }

        let mut out: Vec<Row> = Vec::with_capacity(linear.len().max(new_lines));
        let mut new_cursor_row = 0usize;
        let mut new_cursor_col = 0usize;
        let mut found_cursor = false;

        if new_cols == self.cols {
            out = linear;
            new_cursor_row = cursor_abs_row.min(out.len().saturating_sub(1));
            new_cursor_col = cursor_abs_col;
            found_cursor = true;
        } else {
            let mut i = 0;
            while i < linear.len() {
                let group_start = i;
                while i + 1 < linear.len() && linear[i].is_wrapped() {
                    i += 1;
                }
                let group_end = i; // inclusive
                i += 1;

                // Flatten logical line's cells along with per-cell metadata.
                let cursor_in_group = cursor_abs_row >= group_start && cursor_abs_row <= group_end;
                let mut cursor_flat: Option<usize> = None;
                let mut flat: Vec<RichCell> = Vec::new();
                for (r_offset, row) in linear[group_start..=group_end].iter().enumerate() {
                    let abs_r = group_start + r_offset;
                    let wrapped = r_offset < (group_end - group_start);
                    let row_end = if wrapped {
                        row.cells.len()
                    } else {
                        let mut end = (row.occ as usize).min(row.cells.len());
                        while end > 0 {
                            let c = row.cells[end - 1];
                            if !c.is_empty_for_clear() || c.mark_part != mark_raw::NONE {
                                break;
                            }
                            end -= 1;
                        }
                        if cursor_in_group && abs_r == cursor_abs_row {
                            end = end.max(cursor_abs_col + 1).min(row.cells.len());
                        }
                        end
                    };
                    for col in 0..row_end {
                        let mut cell = row.cells[col];
                        cell.flags.remove(Flags::WRAPLINE);
                        if cell.flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                            continue;
                        }
                        if cursor_in_group && abs_r == cursor_abs_row && col == cursor_abs_col {
                            cursor_flat = Some(flat.len());
                        }
                        let rich = RichCell {
                            cell,
                            mark: row.cell_mark(col),
                            hyperlink: row.hyperlink_id(col),
                            image: row.image_at(col),
                            zerowidth: row.zerowidth(col).map(|s| s.to_vec()),
                            underline_color: row.underline_color(col),
                        };
                        flat.push(rich);
                    }
                    if cursor_in_group && abs_r == cursor_abs_row && cursor_flat.is_none() {
                        cursor_flat = Some(flat.len());
                    }
                }

                if flat.is_empty() {
                    if cursor_in_group {
                        new_cursor_row = out.len();
                        new_cursor_col = 0;
                        found_cursor = true;
                    }
                    out.push(Row::new(new_cols));
                    continue;
                }

                // Rewrap `flat` into rows of width `new_cols`.
                let mut cur = Row::new(new_cols);
                let mut col = 0usize;
                for (idx, item) in flat.into_iter().enumerate() {
                    if item.cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                        continue;
                    }
                    let wide = item.cell.flags.contains(Flags::WIDE_CHAR) && new_cols >= 2;
                    let width = if wide { 2 } else { 1 };
                    if col + width > new_cols {
                        if wide && col == new_cols - 1 {
                            cur.cells[col].flags.insert(Flags::LEADING_WIDE_CHAR_SPACER);
                            cur.occ = new_cols as u16;
                        }
                        cur.cells[new_cols - 1].flags.insert(Flags::WRAPLINE);
                        out.push(cur);
                        cur = Row::new(new_cols);
                        col = 0;
                    }
                    if cursor_flat == Some(idx) {
                        new_cursor_row = out.len();
                        new_cursor_col = col;
                        found_cursor = true;
                    }
                    let mut c = item.cell;
                    c.extra_flags = 0;
                    c.mark_part = mark_raw::NONE;
                    if c.c >= 0x80 {
                        cur.has_non_ascii = true;
                    }
                    cur.cells[col] = c;
                    if let Some(m) = item.mark {
                        cur.set_cell_mark(col, Some(m));
                    }
                    if let Some(h) = item.hyperlink {
                        cur.set_hyperlink_id(col, Some(h));
                    }
                    if let Some(img) = item.image {
                        cur.set_image(col, Some(img));
                    }
                    if let Some(zw) = item.zerowidth {
                        for ch in zw {
                            cur.push_zerowidth(col, ch);
                        }
                    }
                    if let Some(uc) = item.underline_color {
                        cur.set_underline_color(col, Some(uc));
                    }
                    if wide {
                        let mut spacer = Cell::BLANK;
                        spacer.bg = c.bg;
                        spacer.flags = Flags::WIDE_CHAR_SPACER;
                        cur.cells[col + 1] = spacer;
                        if let Some(m) = item.mark {
                            cur.set_cell_mark(col + 1, Some(m));
                        }
                        if let Some(h) = item.hyperlink {
                            cur.set_hyperlink_id(col + 1, Some(h));
                        }
                    }
                    col += width;
                    cur.occ = cur.occ.max(col as u16);
                }
                if cursor_in_group && !found_cursor {
                    new_cursor_row = out.len();
                    new_cursor_col = col.min(new_cols.saturating_sub(1));
                    found_cursor = true;
                }
                out.push(cur);
            }
        }

        // Enforce scrollback limit by dropping oldest rows above max_scrollback + new_lines.
        let max_total = self.max_scrollback + new_lines;
        if out.len() > max_total {
            let drop_n = out.len() - max_total;
            out.drain(..drop_n);
            new_cursor_row = new_cursor_row.saturating_sub(drop_n);
        }
        while out.len() < new_lines {
            out.push(Row::new(new_cols));
        }

        let new_history = out.len() - new_lines;
        if !found_cursor {
            new_cursor_row = new_history;
            new_cursor_col = 0;
        }
        cursor_abs_col = new_cursor_col.min(new_cols.saturating_sub(1));
        cursor.line = Line((new_cursor_row as i32 - new_history as i32).clamp(0, new_lines as i32 - 1));
        cursor.column = Column(cursor_abs_col);

        for row in &mut out {
            row.dirty = true;
        }
        self.rows = out;
        self.zero = new_history;
        self.history_len = new_history;
        self.screen_lines = new_lines;
        self.cols = new_cols;
        self.display_offset = self.display_offset.min(self.history_len);
    }

    fn resize_no_reflow(&mut self, new_lines: usize, new_cols: usize, cursor: &mut Point) {
        let mut out = Vec::with_capacity(new_lines);
        for i in 0..new_lines {
            if i < self.screen_lines {
                let idx = self.phys_index(Line(i as i32));
                let mut row = std::mem::replace(
                    &mut self.rows[idx],
                    Row {
                        cells: Vec::new(),
                        dirty: false,
                        occ: 0,
                        mark_id: 0,
                        mark_mask: 0,
                        has_non_ascii: false,
                        extra: None,
                    },
                );
                row.cells.resize(new_cols, Cell::BLANK);
                row.occ = row.occ.min(new_cols as u16);
                if let Some(extra) = row.extra.as_mut() {
                    extra.clear_range(new_cols as u16, u16::MAX);
                    if extra.is_empty() {
                        row.extra = None;
                    }
                }
                if let Some(last) = row.cells.last_mut() {
                    last.flags.remove(Flags::WRAPLINE);
                }
                if row.mark_mask != 0 {
                    row.recompute_mark_summary();
                }
                row.dirty = true;
                out.push(row);
            } else {
                out.push(Row::new(new_cols));
            }
        }
        self.rows = out;
        self.zero = 0;
        self.history_len = 0;
        self.screen_lines = new_lines;
        self.cols = new_cols;
        self.display_offset = 0;
        cursor.line = Line(cursor.line.0.clamp(0, new_lines as i32 - 1));
        cursor.column = Column(cursor.column.0.min(new_cols.saturating_sub(1)));
    }
}

struct RichCell {
    cell: Cell,
    mark: Option<(u32, u8)>,
    hyperlink: Option<u32>,
    image: Option<ImageCell>,
    zerowidth: Option<Vec<char>>,
    underline_color: Option<PackedColor>,
}
