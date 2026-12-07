//! Terminal state machine: primary/alternate screens, cursor, modes, Kitty keyboard stack,
//! dynamic palette overrides, OSC 7 CWD cache, text extraction, and scrollback search.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use bitflags::bitflags;
use regex::RegexBuilder;
use unicode_width::UnicodeWidthChar;

use super::cell::{
    COLOR_COUNT, Cell, Column, Flags, Hyperlink, Line, Match, Overrides, PackedColor, Point, Scroll, VteRgb, mark_raw,
};
use super::grid::{Grid, HyperlinkTable, Row};
use super::selection::{Selection, SelectionRange};

/// Terminal window dimensions in cells and pixels (for `TIOCSWINSZ` and `CSI 14/16/18 t`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowSize {
    pub num_lines: u16,
    pub num_cols: u16,
    pub cell_width: u16,
    pub cell_height: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Beam,
    HollowBlock,
    Hidden,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorStyle {
    pub shape: CursorShape,
    pub blinking: bool,
}

impl Default for CursorStyle {
    fn default() -> Self {
        Self { shape: CursorShape::Block, blinking: true }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Osc52 {
    #[default]
    OnlyCopy,
    OnlyPaste,
    CopyPaste,
    Disabled,
}

#[derive(Clone, Debug)]
pub struct TermConfig {
    pub scrolling_history: usize,
    pub default_cursor_style: CursorStyle,
    pub kitty_keyboard: bool,
    pub semantic_escape_chars: String,
    pub osc52: Osc52,
}

impl Default for TermConfig {
    fn default() -> Self {
        Self {
            scrolling_history: 10_000,
            default_cursor_style: CursorStyle::default(),
            kitty_keyboard: true,
            semantic_escape_chars: ",│`|:\"' ()[]{}<>\t".into(),
            osc52: Osc52::OnlyCopy,
        }
    }
}

bitflags! {
    /// Active DEC / ANSI / Kitty terminal modes (mirrored atomically to the UI thread).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct TermMode: u32 {
        const NONE                    = 0;
        const SHOW_CURSOR             = 1 << 0;
        const APP_CURSOR              = 1 << 1;
        const APP_KEYPAD              = 1 << 2;
        const MOUSE_REPORT_CLICK      = 1 << 3;
        const BRACKETED_PASTE         = 1 << 4;
        const SGR_MOUSE               = 1 << 5;
        const MOUSE_MOTION            = 1 << 6;
        const LINE_WRAP               = 1 << 7;
        const LINE_FEED_NEW_LINE      = 1 << 8;
        const ORIGIN                  = 1 << 9;
        const INSERT                  = 1 << 10;
        const FOCUS_IN_OUT            = 1 << 11;
        const ALT_SCREEN              = 1 << 12;
        const MOUSE_DRAG              = 1 << 13;
        const ALTERNATE_SCROLL        = 1 << 14;
        const SYNC_UPDATE             = 1 << 15;
        const CURSOR_BLINKING         = 1 << 16;
        const URGENCY_HINTS           = 1 << 17;
        const DISAMBIGUATE_ESC_CODES  = 1 << 18;
        const REPORT_EVENT_TYPES      = 1 << 19;
        const REPORT_ALTERNATE_KEYS   = 1 << 20;
        const REPORT_ALL_KEYS_AS_ESC  = 1 << 21;
        const REPORT_ASSOCIATED_TEXT  = 1 << 22;

        const MOUSE_MODE = Self::MOUSE_REPORT_CLICK.bits()
            | Self::MOUSE_MOTION.bits()
            | Self::MOUSE_DRAG.bits();
        const KITTY_KEYBOARD_PROTOCOL = Self::DISAMBIGUATE_ESC_CODES.bits()
            | Self::REPORT_EVENT_TYPES.bits()
            | Self::REPORT_ALTERNATE_KEYS.bits()
            | Self::REPORT_ALL_KEYS_AS_ESC.bits()
            | Self::REPORT_ASSOCIATED_TEXT.bits();
        const ANY_KITTY = Self::KITTY_KEYBOARD_PROTOCOL.bits();
    }
}

/// UI-bound events produced while parsing PTY output (query replies bypass this completely).
#[derive(Clone, Debug)]
pub enum TermEvent {
    Title(String),
    ResetTitle,
    Cwd(PathBuf),
    Bell,
    ClipboardStore(u8, String),
    ClipboardLoad(u8),
    CursorBlinkingChange,
    Exited,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Charset {
    #[default]
    Ascii,
    SpecialGraphics,
}

#[derive(Clone, Copy, Debug)]
pub struct Cursor {
    pub point: Point,
    pub template: Cell,
    pub input_needs_wrap: bool,
    pub charsets: [Charset; 2],
    pub active_charset: usize,
    pub underline_color: Option<PackedColor>,
    pub hyperlink: Option<u32>,
    /// Active inline OSC 133 `(command_id, raw_part)` stamped onto every newly printed cell.
    pub mark: Option<(u32, u8)>,
}

impl Default for Cursor {
    fn default() -> Self {
        Self {
            point: Point::default(),
            template: Cell::BLANK,
            input_needs_wrap: false,
            charsets: [Charset::Ascii; 2],
            active_charset: 0,
            underline_color: None,
            hyperlink: None,
            mark: None,
        }
    }
}

const KITTY_STACK_MAX: usize = 8;

/// Complete terminal emulator state (primary grid, alt grid, cursor, modes, palette, marks).
pub struct Term {
    grid: Grid,
    inactive_grid: Grid,
    pub cursor: Cursor,
    saved_cursor: Cursor,
    inactive_saved_cursor: Cursor,
    pub mode: TermMode,
    /// Scroll region `top..bottom` in 0-based screen line indices (`bottom` exclusive).
    pub scroll_region: Range<usize>,
    tabs: Vec<bool>,
    pub colors: Overrides,
    /// Dynamic cursor style override set via DECSCUSR (`CSI Ps SP q`), if any.
    cursor_style_override: Option<CursorStyle>,
    pub config: TermConfig,
    pub hyperlinks: HyperlinkTable,
    pub selection: Option<Selection>,
    kitty_stack: Vec<u8>,
    inactive_kitty_stack: Vec<u8>,
    /// Last character printed, for `CSI Ps b` (REP).
    pub last_char: Option<char>,
    /// Latest working directory announced by the shell via OSC 7.
    pub osc7_cwd: Option<PathBuf>,
    /// Title stack pushed via `CSI 22;2 t` / popped via `CSI 23;2 t`.
    title_stack: Vec<String>,
    pub current_title: Option<String>,
    /// Generation bumped on palette override changes so renderer rebuilds its LUT only when needed.
    pub palette_gen: u64,
}

impl Term {
    pub fn new(config: TermConfig, rows: usize, cols: usize) -> Self {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let mut mode = TermMode::SHOW_CURSOR | TermMode::LINE_WRAP | TermMode::ALTERNATE_SCROLL;
        if config.default_cursor_style.blinking {
            mode.insert(TermMode::CURSOR_BLINKING);
        }
        Self {
            grid: Grid::new(rows, cols, config.scrolling_history),
            inactive_grid: Grid::new(rows, cols, 0),
            cursor: Cursor::default(),
            saved_cursor: Cursor::default(),
            inactive_saved_cursor: Cursor::default(),
            mode,
            scroll_region: 0..rows,
            tabs: default_tabs(cols),
            colors: Overrides::default(),
            cursor_style_override: None,
            config,
            hyperlinks: HyperlinkTable::default(),
            selection: None,
            kitty_stack: Vec::new(),
            inactive_kitty_stack: Vec::new(),
            last_char: None,
            osc7_cwd: None,
            title_stack: Vec::new(),
            current_title: None,
            palette_gen: 1,
        }
    }

    #[inline]
    pub fn grid(&self) -> &Grid {
        &self.grid
    }

    #[inline]
    pub fn grid_mut(&mut self) -> &mut Grid {
        &mut self.grid
    }

    #[inline]
    pub fn mode(&self) -> TermMode {
        self.mode
    }

    #[inline]
    pub fn colors(&self) -> &Overrides {
        &self.colors
    }

    #[inline]
    pub fn columns(&self) -> usize {
        self.grid.columns()
    }

    #[inline]
    pub fn last_column(&self) -> Column {
        Column(self.grid.columns().saturating_sub(1))
    }

    #[inline]
    pub fn screen_lines(&self) -> usize {
        self.grid.screen_lines()
    }

    #[allow(dead_code)]
    #[inline]
    pub fn total_lines(&self) -> usize {
        self.grid.total_lines()
    }

    #[inline]
    pub fn topmost_line(&self) -> Line {
        self.grid.topmost_line()
    }

    #[inline]
    pub fn bottommost_line(&self) -> Line {
        self.grid.bottommost_line()
    }

    #[inline]
    pub fn hyperlink(&self, id: u32) -> Option<&Arc<Hyperlink>> {
        self.hyperlinks.get(id)
    }

    #[inline]
    #[allow(dead_code)]
    pub fn row_hyperlink(&self, line: Line, col: usize) -> Option<&Arc<Hyperlink>> {
        let row = self.grid.get_row(line)?;
        let id = row.hyperlink_id(col)?;
        self.hyperlinks.get(id)
    }

    #[inline]
    pub fn cursor_style(&self) -> CursorStyle {
        if !self.mode.contains(TermMode::SHOW_CURSOR) {
            return CursorStyle { shape: CursorShape::Hidden, blinking: false };
        }
        let style = self.cursor_style_override.unwrap_or(self.config.default_cursor_style);
        CursorStyle { shape: style.shape, blinking: style.blinking && self.mode.contains(TermMode::CURSOR_BLINKING) }
    }

    pub fn set_cursor_style(&mut self, style: Option<CursorStyle>) -> bool {
        let was_blinking = self.mode.contains(TermMode::CURSOR_BLINKING);
        self.cursor_style_override = style;
        let blinking = style.map_or(self.config.default_cursor_style.blinking, |s| s.blinking);
        self.mode.set(TermMode::CURSOR_BLINKING, blinking);
        was_blinking != blinking
    }

    pub fn set_options(&mut self, config: TermConfig) {
        if !self.mode.contains(TermMode::ALT_SCREEN) {
            self.grid.set_max_scrollback(config.scrolling_history);
        } else {
            self.inactive_grid.set_max_scrollback(config.scrolling_history);
        }
        if self.cursor_style_override.is_none() {
            self.mode.set(TermMode::CURSOR_BLINKING, config.default_cursor_style.blinking);
        }
        self.config = config;
        self.grid.mark_all_dirty();
    }

    /// Sets or clears the active OSC 133 mark stamped onto subsequently printed cells.
    #[inline]
    pub fn set_active_mark(&mut self, mark: Option<(u32, u8)>) {
        self.cursor.mark = mark;
        self.cursor.template.mark_part = mark.map_or(mark_raw::NONE, |(_, p)| p);
    }

    /// Returns true if printable ASCII bytes can use the branchless bulk row-copy path.
    #[inline]
    pub fn can_fast_ascii(&self) -> bool {
        !self.mode.contains(TermMode::INSERT)
            && self.cursor.charsets[self.cursor.active_charset] == Charset::Ascii
            && self.cursor.hyperlink.is_none()
            && self.cursor.underline_color.is_none()
    }

    /// Bulk-writes a slice of printable ASCII bytes (`0x20..=0x7E`), wrapping and scrolling as needed.
    #[inline]
    pub fn write_ascii_run(&mut self, mut bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let cols = self.grid.columns();
        let wrap = self.mode.contains(TermMode::LINE_WRAP);
        let template = self.cursor.template;
        let mark = self.cursor.mark;
        self.last_char = Some(*bytes.last().unwrap() as char);

        while !bytes.is_empty() {
            if self.cursor.input_needs_wrap {
                if wrap {
                    let line = self.cursor.point.line;
                    self.grid.row_mut(line).cells[cols - 1].flags.insert(Flags::WRAPLINE);
                    self.cursor.point.column = Column(0);
                    self.cursor.input_needs_wrap = false;
                    self.linefeed();
                } else {
                    // Without wrap, overwrite the last column with the final byte.
                    let last = *bytes.last().unwrap();
                    let line = self.cursor.point.line;
                    let col = cols - 1;
                    let row = self.grid.row_mut(line);
                    if row.extra.is_some() {
                        row.clear_cell_extra(col);
                    }
                    let mut c = template;
                    c.c = u32::from(last);
                    row.cells[col] = c;
                    if let Some((id, part)) = mark {
                        row.set_cell_mark(col, Some((id, part)));
                    }
                    row.occ = cols as u16;
                    row.dirty = true;
                    return;
                }
            }

            let line = self.cursor.point.line;
            let col = self.cursor.point.column.0;
            let avail = cols - col;
            let take = bytes.len().min(avail);
            let row = self.grid.row_mut(line);

            if row.has_non_ascii {
                fix_wide_boundary(row, col, col + take);
            }
            if row.extra.is_some() {
                for c in col..col + take {
                    row.clear_cell_extra(c);
                }
            }

            let fast_mark = match mark {
                None => row.mark_mask == 0,
                Some((id, _)) => row.mark_mask == 0 || row.mark_id == id,
            };

            let mut cell = template;
            let dst_slice = &mut row.cells[col..col + take];
            let src_slice = &bytes[..take];
            if fast_mark {
                if let Some((id, part)) = mark {
                    row.mark_id = id;
                    row.mark_mask |= 1 << part;
                    cell.mark_part = part;
                } else {
                    cell.mark_part = mark_raw::NONE;
                }
                for (dst, &b) in dst_slice.iter_mut().zip(src_slice) {
                    cell.c = u32::from(b);
                    *dst = cell;
                }
            } else {
                cell.mark_part = mark_raw::NONE;
                for (offset, &b) in src_slice.iter().enumerate() {
                    cell.c = u32::from(b);
                    row.cells[col + offset] = cell;
                    row.set_cell_mark(col + offset, mark);
                }
                if mark.is_none() && row.mark_mask != 0 {
                    row.recompute_mark_summary();
                }
            }

            let new_end = col + take;
            if new_end > row.occ as usize {
                row.occ = new_end as u16;
            }
            row.dirty = true;

            if new_end == cols {
                self.cursor.point.column = Column(cols - 1);
                self.cursor.input_needs_wrap = true;
            } else {
                self.cursor.point.column = Column(new_end);
            }
            bytes = &bytes[take..];
        }
    }

    /// Bulk-writes a valid printable UTF-8 run (`b >= 0x20 && b != 0x7f`), holding `&mut Row`
    /// across characters on the same line when no hyperlink/underline-color/insert mode is active.
    pub fn write_utf8_run(&mut self, s: &str) {
        if !self.can_fast_ascii() {
            for ch in s.chars() {
                self.put_char(ch);
            }
            return;
        }
        let cols = self.grid.columns();
        let wrap = self.mode.contains(TermMode::LINE_WRAP);
        let template = self.cursor.template;
        let mark = self.cursor.mark;
        let mut iter = s.chars().peekable();
        while let Some(&ch) = iter.peek() {
            let width = fast_char_width(ch);
            if width == 0 {
                iter.next();
                self.put_char(ch);
                continue;
            }
            if width == 2 && cols < 2 {
                iter.next();
                continue;
            }
            if self.cursor.input_needs_wrap || (width == 2 && self.cursor.point.column.0 + 2 > cols) {
                iter.next();
                self.put_char(ch);
                continue;
            }
            let line = self.cursor.point.line;
            let mut col = self.cursor.point.column.0;
            let row = self.grid.row_mut(line);
            let fast_mark = match mark {
                None => row.mark_mask == 0,
                Some((id, _)) => row.mark_mask == 0 || row.mark_id == id,
            };
            if !fast_mark || row.extra.is_some() {
                iter.next();
                self.put_char(ch);
                continue;
            }
            if row.has_non_ascii {
                fix_wide_boundary(row, col, col + 1);
            }
            let mut base = template;
            if let Some((id, part)) = mark {
                row.mark_id = id;
                row.mark_mask |= 1 << part;
                base.mark_part = part;
            } else {
                base.mark_part = mark_raw::NONE;
            }
            let mut last = ch;
            while let Some(&c) = iter.peek() {
                let w = fast_char_width(c);
                if w == 0 || col + w > cols {
                    break;
                }
                iter.next();
                last = c;
                if row.has_non_ascii && col + w < cols && row.cells[col + w].flags.contains(Flags::WIDE_CHAR_SPACER) {
                    row.cells[col + w] = Cell::BLANK;
                }
                if w == 1 {
                    let mut cell = base;
                    cell.c = c as u32;
                    if cell.c >= 0x80 {
                        row.has_non_ascii = true;
                    }
                    row.cells[col] = cell;
                    col += 1;
                } else {
                    row.has_non_ascii = true;
                    let mut cell = base;
                    cell.c = c as u32;
                    cell.flags.insert(Flags::WIDE_CHAR);
                    row.cells[col] = cell;
                    let mut spacer = Cell::BLANK;
                    spacer.bg = base.bg;
                    spacer.flags = Flags::WIDE_CHAR_SPACER;
                    spacer.mark_part = base.mark_part;
                    row.cells[col + 1] = spacer;
                    col += 2;
                }
            }
            if col > row.occ as usize {
                row.occ = col as u16;
            }
            row.dirty = true;
            self.last_char = Some(last);
            if col >= cols {
                self.cursor.point.column = Column(cols - 1);
                self.cursor.input_needs_wrap = true;
                if !wrap {
                    // Remaining chars overwrite the last column via `put_char`.
                    for rem in iter {
                        self.put_char(rem);
                    }
                    return;
                }
            } else {
                self.cursor.point.column = Column(col);
            }
        }
    }

    /// Writes a single Unicode character (handles DEC Special Graphics, wide CJK, combining marks,
    /// insert mode, OSC 8 hyperlinks, underline color, and inline OSC 133 marks).
    pub fn put_char(&mut self, mut ch: char) {
        if self.cursor.charsets[self.cursor.active_charset] == Charset::SpecialGraphics {
            ch = map_dec_special(ch);
        }
        let width = fast_char_width(ch);
        if width == 0 {
            if ch < ' ' || ch == '\u{7f}' {
                return;
            }
            // Combining / zero-width character attaches to the previous cell.
            let line = self.cursor.point.line;
            let col = if self.cursor.input_needs_wrap {
                self.cursor.point.column.0
            } else if self.cursor.point.column.0 > 0 {
                self.cursor.point.column.0 - 1
            } else {
                return;
            };
            let row = self.grid.row_mut(line);
            let target = if row.cells[col].flags.contains(Flags::WIDE_CHAR_SPACER) && col > 0 { col - 1 } else { col };
            row.push_zerowidth(target, ch);
            return;
        }

        self.last_char = Some(ch);
        let cols = self.grid.columns();
        let wrap = self.mode.contains(TermMode::LINE_WRAP);

        if width == 2 && cols < 2 {
            return;
        }

        if self.cursor.input_needs_wrap || (width == 2 && self.cursor.point.column.0 + 2 > cols) {
            if wrap {
                let line = self.cursor.point.line;
                if width == 2 && !self.cursor.input_needs_wrap && self.cursor.point.column.0 == cols - 1 {
                    let bg = self.cursor.template.bg;
                    let row = self.grid.row_mut(line);
                    row.clear_range(cols - 1, cols, bg);
                    row.cells[cols - 1].flags.insert(Flags::LEADING_WIDE_CHAR_SPACER);
                    row.occ = cols as u16;
                }
                self.grid.row_mut(line).cells[cols - 1].flags.insert(Flags::WRAPLINE);
                self.cursor.point.column = Column(0);
                self.cursor.input_needs_wrap = false;
                self.linefeed();
            } else if width == 2 {
                return;
            } else {
                self.cursor.point.column = Column(cols - 1);
                self.cursor.input_needs_wrap = false;
            }
        }

        let line = self.cursor.point.line;
        let col = self.cursor.point.column.0;
        let template = self.cursor.template;
        let hyperlink = self.cursor.hyperlink;
        let ul_color = self.cursor.underline_color;
        let mark = self.cursor.mark;

        if self.mode.contains(TermMode::INSERT) {
            self.grid.row_mut(line).insert_blank(col, width, template.bg);
        }

        let row = self.grid.row_mut(line);
        if row.has_non_ascii {
            fix_wide_boundary(row, col, col + width);
        }
        let had_mark_diff = row.mark_mask != 0 && mark.is_none();
        row.clear_cell_extra(col);
        let mut cell = template;
        cell.c = ch as u32;
        cell.mark_part = mark_raw::NONE;
        cell.extra_flags = 0;
        if width == 2 {
            cell.flags.insert(Flags::WIDE_CHAR);
        }
        row.cells[col] = cell;
        if ch as u32 >= 0x80 || width == 2 {
            row.has_non_ascii = true;
        }
        if let Some(hid) = hyperlink {
            row.set_hyperlink_id(col, Some(hid));
        }
        if let Some(uc) = ul_color {
            row.set_underline_color(col, Some(uc));
        }
        row.set_cell_mark(col, mark);

        if width == 2 && col + 1 < cols {
            row.clear_cell_extra(col + 1);
            let mut spacer = Cell::BLANK;
            spacer.bg = template.bg;
            spacer.flags = Flags::WIDE_CHAR_SPACER;
            row.cells[col + 1] = spacer;
            if let Some(hid) = hyperlink {
                row.set_hyperlink_id(col + 1, Some(hid));
            }
            row.set_cell_mark(col + 1, mark);
        }
        if had_mark_diff {
            row.recompute_mark_summary();
        }
        let end = (col + width).min(cols);
        row.occ = row.occ.max(end as u16);
        row.dirty = true;

        if col + width >= cols {
            self.cursor.point.column = Column(cols - 1);
            self.cursor.input_needs_wrap = true;
        } else {
            self.cursor.point.column = Column(col + width);
        }
    }

    #[inline]
    pub fn linefeed(&mut self) {
        let bottom = self.scroll_region.end.saturating_sub(1) as i32;
        if self.cursor.point.line.0 == bottom {
            let (top, end) = (self.scroll_region.start, self.scroll_region.end);
            let bg = self.cursor.template.bg;
            self.scroll_up_region(top, end, 1, bg);
        } else if self.cursor.point.line.0 + 1 < self.grid.screen_lines() as i32 {
            self.cursor.point.line.0 += 1;
        }
    }

    #[inline]
    pub fn scroll_up_region(&mut self, top: usize, bottom: usize, count: usize, bg: PackedColor) {
        let full = top == 0 && bottom == self.grid.screen_lines();
        self.grid.scroll_up(top, bottom, count, bg);
        if full && let Some(sel) = self.selection.as_mut() {
            sel.shift_up(count as i32, self.grid.topmost_line());
        }
        if self.hyperlinks.len() > 8192 {
            self.hyperlinks.gc(&mut self.grid, &mut self.cursor.hyperlink);
        }
    }

    #[inline]
    pub fn scroll_down_region(&mut self, top: usize, bottom: usize, count: usize, bg: PackedColor) {
        self.grid.scroll_down(top, bottom, count, bg);
    }

    pub fn reverse_index(&mut self) {
        let top = self.scroll_region.start as i32;
        if self.cursor.point.line.0 == top {
            let (s, e) = (self.scroll_region.start, self.scroll_region.end);
            let bg = self.cursor.template.bg;
            self.grid.scroll_down(s, e, 1, bg);
        } else if self.cursor.point.line.0 > 0 {
            self.cursor.point.line.0 -= 1;
        }
    }

    #[inline]
    pub fn carriage_return(&mut self) {
        self.cursor.point.column = Column(0);
        self.cursor.input_needs_wrap = false;
    }

    #[inline]
    pub fn backspace(&mut self) {
        if self.cursor.input_needs_wrap {
            self.cursor.input_needs_wrap = false;
            return;
        }
        if self.cursor.point.column.0 > 0 {
            self.cursor.point.column.0 -= 1;
        }
    }

    pub fn goto(&mut self, line: i32, col: usize) {
        let (min_l, max_l) = if self.mode.contains(TermMode::ORIGIN) {
            (self.scroll_region.start as i32, self.scroll_region.end.saturating_sub(1) as i32)
        } else {
            (0, self.grid.screen_lines().saturating_sub(1) as i32)
        };
        let target_l = if self.mode.contains(TermMode::ORIGIN) {
            (self.scroll_region.start as i32 + line).clamp(min_l, max_l)
        } else {
            line.clamp(min_l, max_l)
        };
        self.cursor.point.line = Line(target_l);
        self.cursor.point.column = Column(col.min(self.grid.columns().saturating_sub(1)));
        self.cursor.input_needs_wrap = false;
    }

    #[inline]
    pub fn goto_col(&mut self, col: usize) {
        self.cursor.point.column = Column(col.min(self.grid.columns().saturating_sub(1)));
        self.cursor.input_needs_wrap = false;
    }

    pub fn goto_line(&mut self, line: i32) {
        let col = self.cursor.point.column.0;
        self.goto(line, col);
    }

    pub fn move_up(&mut self, count: usize) {
        let top = if self.cursor.point.line.0 >= self.scroll_region.start as i32 {
            self.scroll_region.start as i32
        } else {
            0
        };
        self.cursor.point.line = Line((self.cursor.point.line.0 - count as i32).max(top));
        self.cursor.input_needs_wrap = false;
    }

    pub fn move_down(&mut self, count: usize) {
        let bot = if self.cursor.point.line.0 < self.scroll_region.end as i32 {
            self.scroll_region.end.saturating_sub(1) as i32
        } else {
            self.grid.screen_lines().saturating_sub(1) as i32
        };
        self.cursor.point.line = Line((self.cursor.point.line.0 + count as i32).min(bot));
        self.cursor.input_needs_wrap = false;
    }

    pub fn move_forward(&mut self, count: usize) {
        let max_c = self.grid.columns().saturating_sub(1);
        self.cursor.point.column = Column((self.cursor.point.column.0 + count).min(max_c));
        self.cursor.input_needs_wrap = false;
    }

    pub fn move_backward(&mut self, count: usize) {
        self.cursor.point.column = Column(self.cursor.point.column.0.saturating_sub(count));
        self.cursor.input_needs_wrap = false;
    }

    pub fn tab(&mut self, count: usize) {
        let cols = self.grid.columns();
        let mut col = self.cursor.point.column.0;
        for _ in 0..count {
            if col + 1 >= cols {
                col = cols - 1;
                break;
            }
            col += 1;
            while col + 1 < cols && !self.tabs.get(col).copied().unwrap_or(false) {
                col += 1;
            }
        }
        self.cursor.point.column = Column(col);
        self.cursor.input_needs_wrap = false;
    }

    pub fn back_tab(&mut self, count: usize) {
        let mut col = self.cursor.point.column.0;
        for _ in 0..count {
            if col == 0 {
                break;
            }
            col -= 1;
            while col > 0 && !self.tabs.get(col).copied().unwrap_or(false) {
                col -= 1;
            }
        }
        self.cursor.point.column = Column(col);
        self.cursor.input_needs_wrap = false;
    }

    pub fn set_tab_stop(&mut self) {
        let col = self.cursor.point.column.0;
        if let Some(slot) = self.tabs.get_mut(col) {
            *slot = true;
        }
    }

    pub fn clear_tab_stop(&mut self, mode: u16) {
        match mode {
            0 => {
                if let Some(slot) = self.tabs.get_mut(self.cursor.point.column.0) {
                    *slot = false;
                }
            },
            3 => self.tabs.fill(false),
            _ => {},
        }
    }

    pub fn clear_line(&mut self, mode: u16) {
        let line = self.cursor.point.line;
        let col = self.cursor.point.column.0;
        let cols = self.grid.columns();
        let bg = self.cursor.template.bg;
        match mode {
            0 => {
                let row = self.grid.row_mut(line);
                if row.has_non_ascii {
                    fix_wide_boundary(row, col, cols);
                }
                row.clear_range(col, cols, bg);
            },
            1 => {
                let end = (col + 1).min(cols);
                let row = self.grid.row_mut(line);
                if row.has_non_ascii {
                    fix_wide_boundary(row, 0, end);
                }
                row.clear_range(0, end, bg);
            },
            2 => self.grid.row_mut(line).reset(bg),
            _ => {},
        }
    }

    pub fn clear_screen(&mut self, mode: u16) {
        let line = self.cursor.point.line.0;
        let lines = self.grid.screen_lines() as i32;
        let bg = self.cursor.template.bg;
        match mode {
            0 => {
                self.clear_line(0);
                for l in line + 1..lines {
                    self.grid.row_mut(Line(l)).reset(bg);
                }
            },
            1 => {
                for l in 0..line {
                    self.grid.row_mut(Line(l)).reset(bg);
                }
                self.clear_line(1);
            },
            2 => {
                if self.mode.contains(TermMode::ALT_SCREEN) {
                    for l in 0..lines {
                        self.grid.row_mut(Line(l)).reset(bg);
                    }
                } else {
                    let mut last_nonempty: i32 = -1;
                    for l in (0..lines).rev() {
                        let r = self.grid.row(Line(l));
                        if !r.is_clear() || r.mark_mask != 0 {
                            last_nonempty = l;
                            break;
                        }
                    }
                    let positions = (last_nonempty + 1) as usize;
                    let screen = lines as usize;
                    if positions > 0 {
                        self.grid.scroll_up(0, screen, positions, bg);
                    }
                    for l in 0..screen.saturating_sub(positions) {
                        self.grid.row_mut(Line(l as i32)).reset(bg);
                    }
                }
                self.selection = None;
            },
            3 => self.grid.clear_history(),
            _ => {},
        }
    }

    pub fn erase_chars(&mut self, count: usize) {
        let line = self.cursor.point.line;
        let col = self.cursor.point.column.0;
        let cols = self.grid.columns();
        let end = (col + count.max(1)).min(cols);
        let bg = self.cursor.template.bg;
        let row = self.grid.row_mut(line);
        if row.has_non_ascii {
            fix_wide_boundary(row, col, end);
        }
        row.clear_range(col, end, bg);
    }

    pub fn insert_blank(&mut self, count: usize) {
        let line = self.cursor.point.line;
        let col = self.cursor.point.column.0;
        let bg = self.cursor.template.bg;
        self.grid.row_mut(line).insert_blank(col, count.max(1), bg);
    }

    pub fn delete_chars(&mut self, count: usize) {
        let line = self.cursor.point.line;
        let col = self.cursor.point.column.0;
        let bg = self.cursor.template.bg;
        self.grid.row_mut(line).delete_chars(col, count.max(1), bg);
    }

    pub fn insert_blank_lines(&mut self, count: usize) {
        let l = self.cursor.point.line.0 as usize;
        if self.scroll_region.contains(&l) {
            let end = self.scroll_region.end;
            let bg = self.cursor.template.bg;
            self.grid.scroll_down(l, end, count.max(1), bg);
        }
    }

    pub fn delete_lines(&mut self, count: usize) {
        let l = self.cursor.point.line.0 as usize;
        if self.scroll_region.contains(&l) {
            let end = self.scroll_region.end;
            let bg = self.cursor.template.bg;
            self.grid.scroll_up(l, end, count.max(1), bg);
        }
    }

    pub fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        let lines = self.grid.screen_lines();
        let top = top.saturating_sub(1);
        let bottom = bottom.unwrap_or(lines).min(lines);
        if top + 1 < bottom {
            self.scroll_region = top..bottom;
        } else {
            self.scroll_region = 0..lines;
        }
        self.goto(0, 0);
    }

    pub fn save_cursor(&mut self) {
        self.saved_cursor = self.cursor;
    }

    pub fn restore_cursor(&mut self) {
        // Keep active OSC 133 mark intact so prompt saves/restores do not drop mark tagging.
        let active_mark = self.cursor.mark;
        self.cursor = self.saved_cursor;
        self.cursor.point.line = Line(self.cursor.point.line.0.clamp(0, self.grid.screen_lines() as i32 - 1));
        self.cursor.point.column = Column(self.cursor.point.column.0.min(self.grid.columns().saturating_sub(1)));
        self.set_active_mark(active_mark);
    }

    pub fn swap_alt(&mut self, enter: bool) {
        let in_alt = self.mode.contains(TermMode::ALT_SCREEN);
        if enter == in_alt {
            return;
        }
        self.selection = None;
        if enter {
            self.saved_cursor = self.cursor;
            std::mem::swap(&mut self.grid, &mut self.inactive_grid);
            std::mem::swap(&mut self.saved_cursor, &mut self.inactive_saved_cursor);
            std::mem::swap(&mut self.kitty_stack, &mut self.inactive_kitty_stack);
            let lines = self.inactive_grid.screen_lines();
            let cols = self.inactive_grid.columns();
            let mut dummy = Point::default();
            self.grid.resize(lines, cols, false, &mut dummy);
            for l in 0..lines {
                self.grid.row_mut(Line(l as i32)).reset(PackedColor::BG);
            }
            self.cursor = Cursor::default();
            self.scroll_region = 0..lines;
            self.mode.insert(TermMode::ALT_SCREEN);
        } else {
            std::mem::swap(&mut self.grid, &mut self.inactive_grid);
            std::mem::swap(&mut self.saved_cursor, &mut self.inactive_saved_cursor);
            std::mem::swap(&mut self.kitty_stack, &mut self.inactive_kitty_stack);
            self.cursor = self.saved_cursor;
            self.cursor.point.line = Line(self.cursor.point.line.0.clamp(0, self.grid.screen_lines() as i32 - 1));
            self.cursor.point.column = Column(self.cursor.point.column.0.min(self.grid.columns().saturating_sub(1)));
            self.scroll_region = 0..self.grid.screen_lines();
            self.mode.remove(TermMode::ALT_SCREEN);
        }
        self.sync_kitty_mode();
        self.grid.mark_all_dirty();
    }

    pub fn reset_state(&mut self) {
        if self.mode.contains(TermMode::ALT_SCREEN) {
            self.swap_alt(false);
        }
        let rows = self.grid.screen_lines();
        let cols = self.grid.columns();
        for l in 0..rows {
            self.grid.row_mut(Line(l as i32)).reset(PackedColor::BG);
        }
        self.grid.clear_history();
        self.cursor = Cursor::default();
        self.saved_cursor = Cursor::default();
        self.colors = Overrides::default();
        self.palette_gen = self.palette_gen.wrapping_add(1);
        self.cursor_style_override = None;
        self.scroll_region = 0..rows;
        self.tabs = default_tabs(cols);
        self.kitty_stack.clear();
        self.inactive_kitty_stack.clear();
        self.selection = None;
        self.mode = TermMode::SHOW_CURSOR | TermMode::LINE_WRAP | TermMode::ALTERNATE_SCROLL;
        if self.config.default_cursor_style.blinking {
            self.mode.insert(TermMode::CURSOR_BLINKING);
        }
        self.grid.mark_all_dirty();
    }

    pub fn soft_reset(&mut self) {
        self.cursor.template = Cell::BLANK;
        self.cursor.underline_color = None;
        self.cursor.hyperlink = None;
        self.cursor.input_needs_wrap = false;
        self.mode.remove(TermMode::INSERT | TermMode::ORIGIN | TermMode::APP_CURSOR | TermMode::APP_KEYPAD);
        self.mode.insert(TermMode::SHOW_CURSOR | TermMode::LINE_WRAP);
        self.scroll_region = 0..self.grid.screen_lines();
        self.saved_cursor = Cursor::default();
    }

    pub fn set_hyperlink(&mut self, link: Option<Hyperlink>) {
        self.cursor.hyperlink = link.map(|l| self.hyperlinks.intern(l.id, l.uri));
    }

    pub fn set_color(&mut self, index: usize, color: Option<VteRgb>) {
        if index < COLOR_COUNT && self.colors[index] != color {
            self.colors[index] = color;
            self.palette_gen = self.palette_gen.wrapping_add(1);
            self.grid.mark_all_dirty();
        }
    }

    pub fn push_title(&mut self) {
        if self.title_stack.len() < 16 {
            self.title_stack.push(self.current_title.clone().unwrap_or_default());
        }
    }

    pub fn pop_title(&mut self) -> Option<String> {
        let popped = self.title_stack.pop()?;
        self.current_title = if popped.is_empty() { None } else { Some(popped.clone()) };
        Some(popped)
    }

    pub fn kitty_flags(&self) -> u8 {
        self.kitty_stack.last().copied().unwrap_or(0)
    }

    pub fn push_kitty_flags(&mut self, flags: u8) {
        if !self.config.kitty_keyboard {
            return;
        }
        if self.kitty_stack.len() >= KITTY_STACK_MAX {
            self.kitty_stack.remove(0);
        }
        self.kitty_stack.push(flags & 0x1f);
        self.sync_kitty_mode();
    }

    pub fn pop_kitty_flags(&mut self, count: usize) {
        let n = count.max(1).min(self.kitty_stack.len());
        self.kitty_stack.truncate(self.kitty_stack.len() - n);
        self.sync_kitty_mode();
    }

    pub fn set_kitty_flags(&mut self, flags: u8, mode: u16) {
        if !self.config.kitty_keyboard {
            return;
        }
        let flags = flags & 0x1f;
        let cur = self.kitty_stack.last().copied().unwrap_or(0);
        let next = match mode {
            1 => flags,
            2 => cur | flags,
            3 => cur & !flags,
            _ => return,
        };
        if let Some(top) = self.kitty_stack.last_mut() {
            *top = next;
        } else if next != 0 {
            self.kitty_stack.push(next);
        }
        self.sync_kitty_mode();
    }

    fn sync_kitty_mode(&mut self) {
        let flags = self.kitty_flags();
        self.mode.set(TermMode::DISAMBIGUATE_ESC_CODES, flags & 1 != 0);
        self.mode.set(TermMode::REPORT_EVENT_TYPES, flags & 2 != 0);
        self.mode.set(TermMode::REPORT_ALTERNATE_KEYS, flags & 4 != 0);
        self.mode.set(TermMode::REPORT_ALL_KEYS_AS_ESC, flags & 8 != 0);
        self.mode.set(TermMode::REPORT_ASSOCIATED_TEXT, flags & 16 != 0);
    }

    pub fn scroll_display(&mut self, scroll: Scroll) {
        let cur = self.grid.display_offset() as i32;
        let lines = self.grid.screen_lines() as i32;
        let next = match scroll {
            Scroll::Delta(d) => (cur + d).max(0) as usize,
            Scroll::PageUp => (cur + lines).max(0) as usize,
            Scroll::PageDown => (cur - lines).max(0) as usize,
            Scroll::Top => self.grid.history_size(),
            Scroll::Bottom => 0,
        };
        self.grid.set_display_offset(next);
    }

    pub fn resize(&mut self, new_rows: usize, new_cols: usize) {
        let new_rows = new_rows.max(1);
        let new_cols = new_cols.max(1);
        let in_alt = self.mode.contains(TermMode::ALT_SCREEN);
        self.selection = None;
        self.grid.resize(new_rows, new_cols, !in_alt, &mut self.cursor.point);
        if in_alt {
            self.inactive_grid.resize(new_rows, new_cols, true, &mut self.inactive_saved_cursor.point);
        } else {
            let mut dummy = Point::default();
            self.inactive_grid.resize(new_rows, new_cols, false, &mut dummy);
        }
        self.cursor.input_needs_wrap = false;
        self.saved_cursor.point.line = Line(self.saved_cursor.point.line.0.clamp(0, new_rows as i32 - 1));
        self.saved_cursor.point.column = Column(self.saved_cursor.point.column.0.min(new_cols.saturating_sub(1)));
        self.scroll_region = 0..new_rows;
        self.tabs = default_tabs(new_cols);
    }

    pub fn selection_range(&self) -> Option<SelectionRange> {
        self.selection.as_ref()?.to_range(&self.grid, &self.config.semantic_escape_chars)
    }

    pub fn selection_to_string(&self) -> Option<String> {
        let range = self.selection_range()?;
        if range.is_block {
            let mut out = String::new();
            for l in range.start.line.0..=range.end.line.0 {
                if l > range.start.line.0 {
                    out.push('\n');
                }
                append_line_slice(&self.grid, Line(l), range.start.column.0, range.end.column.0, true, &mut out);
            }
            Some(out)
        } else {
            Some(self.bounds_to_string(range.start, range.end))
        }
    }

    pub fn bounds_to_string(&self, start: Point, end: Point) -> String {
        if start > end {
            return String::new();
        }
        let cols = self.grid.columns();
        let top = self.grid.topmost_line().0;
        let bot = self.grid.bottommost_line().0;
        let l0 = start.line.0.clamp(top, bot);
        let l1 = end.line.0.clamp(top, bot);
        let mut out = String::new();
        for l in l0..=l1 {
            let c0 = if l == l0 { start.column.0.min(cols.saturating_sub(1)) } else { 0 };
            let c1 = if l == l1 { end.column.0.min(cols.saturating_sub(1)) } else { cols.saturating_sub(1) };
            let wrapped = self.grid.row(Line(l)).is_wrapped() && c1 + 1 == cols;
            let trim_right = !wrapped;
            append_line_slice(&self.grid, Line(l), c0, c1, trim_right, &mut out);
            if l < l1 && !wrapped {
                out.push('\n');
            }
        }
        out
    }

    /// Plain-text smart-case scrollback search returning up to `max_matches` newest matches (oldest first).
    pub fn search_plain(&self, query: &str, max_matches: usize) -> Vec<Match> {
        if query.is_empty() || max_matches == 0 {
            return Vec::new();
        }
        let case_sensitive = query.chars().any(char::is_uppercase);
        let Ok(re) = RegexBuilder::new(&regex::escape(query)).case_insensitive(!case_sensitive).build() else {
            return Vec::new();
        };
        let top = self.grid.topmost_line().0;
        let bot = self.grid.bottommost_line().0;
        let cols = self.grid.columns();
        let mut matches = Vec::new();

        // Walk logical (unwrapped) lines so matches spanning soft wraps are found seamlessly.
        let mut text = String::new();
        let mut positions: Vec<(usize, Point)> = Vec::new();
        let mut l = top;
        while l <= bot {
            text.clear();
            positions.clear();
            loop {
                let row = self.grid.row(Line(l));
                let wrapped = row.is_wrapped() && l < bot;
                let end = if wrapped { cols } else { trimmed_row_len(row) };
                for c in 0..end {
                    let cell = row.cells[c];
                    if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                        continue;
                    }
                    let pt = Point::new(Line(l), Column(c));
                    let ch = cell.ch();
                    positions.push((text.len(), pt));
                    text.push(ch);
                    if let Some(zw) = row.zerowidth(c) {
                        for &z in zw {
                            text.push(z);
                        }
                    }
                }
                l += 1;
                if !wrapped {
                    break;
                }
            }
            if text.is_empty() {
                continue;
            }
            for m in re.find_iter(&text) {
                let s_idx = positions.partition_point(|&(off, _)| off < m.start());
                let e_idx = positions.partition_point(|&(off, _)| off < m.end()).saturating_sub(1);
                if let (Some(&(_, sp)), Some(&(_, mut ep))) = (positions.get(s_idx), positions.get(e_idx)) {
                    if self.grid.row(ep.line).cells[ep.column.0].flags.contains(Flags::WIDE_CHAR)
                        && ep.column.0 + 1 < cols
                    {
                        ep.column.0 += 1;
                    }
                    matches.push(sp..=ep);
                }
            }
        }
        if matches.len() > max_matches {
            let drop_n = matches.len() - max_matches;
            matches.drain(..drop_n);
        }
        matches
    }

    /// Computes a lightweight FNV-1a hash of visible text and cursor coordinates (used by `lag.rs`).
    #[cfg(feature = "lag")]
    pub fn content_hash(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mix = |h: &mut u64, v: u64| {
            *h ^= v;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        let top = -(self.grid.display_offset() as i32);
        for r in 0..self.grid.screen_lines() {
            let row = self.grid.row(Line(top + r as i32));
            let n = (row.occ as usize).min(row.cells.len());
            mix(&mut h, n as u64);
            for cell in &row.cells[..n] {
                mix(&mut h, u64::from(cell.c));
            }
        }
        mix(&mut h, self.cursor.point.line.0 as u64);
        mix(&mut h, self.cursor.point.column.0 as u64);
        h
    }
}

fn default_tabs(cols: usize) -> Vec<bool> {
    (0..cols).map(|c| c > 0 && c % 8 == 0).collect()
}

fn fix_wide_boundary(row: &mut Row, start: usize, end: usize) {
    let cols = row.cells.len();
    if start < cols && row.cells[start].flags.contains(Flags::WIDE_CHAR_SPACER) && start > 0 {
        row.cells[start - 1].c = b' ' as u32;
        row.cells[start - 1].flags.remove(Flags::WIDE_CHAR);
    }
    if end > 0 && end < cols && row.cells[end].flags.contains(Flags::WIDE_CHAR_SPACER) {
        row.cells[end].c = b' ' as u32;
        row.cells[end].flags.remove(Flags::WIDE_CHAR_SPACER);
    }
}

fn trimmed_row_len(row: &Row) -> usize {
    let mut end = (row.occ as usize).min(row.cells.len());
    while end > 0 {
        let c = row.cells[end - 1];
        if c.c != b' ' as u32 && c.c != 0 {
            break;
        }
        end -= 1;
    }
    end
}

fn append_line_slice(grid: &Grid, line: Line, c0: usize, c1: usize, trim_right: bool, out: &mut String) {
    let row = grid.row(line);
    let mut end = (c1 + 1).min(row.cells.len());
    if trim_right {
        while end > c0 {
            let c = row.cells[end - 1];
            if c.c != b' ' as u32 && c.c != 0 {
                break;
            }
            if c.flags.contains(Flags::WIDE_CHAR_SPACER) {
                break;
            }
            end -= 1;
        }
    }
    for c in c0..end {
        let cell = row.cells[c];
        if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
            continue;
        }
        out.push(cell.ch());
        if let Some(zw) = row.zerowidth(c) {
            for &z in zw {
                out.push(z);
            }
        }
    }
}

/// Table-free fast display width for the hottest printable ranges; matches `UnicodeWidthChar::width`.
#[inline]
fn fast_char_width(c: char) -> usize {
    let cp = c as u32;
    if cp <= 0x7e {
        return usize::from(cp >= 0x20);
    }
    if (0x00a1..=0x02ff).contains(&cp) && cp != 0x00ad {
        return 1;
    }
    if (0x0370..=0x0482).contains(&cp) || (0x048a..=0x052f).contains(&cp) || (0x2500..=0x259f).contains(&cp) {
        return 1;
    }
    if (0x4e00..=0x9fff).contains(&cp)
        || (0x3041..=0x3096).contains(&cp)
        || (0x30a0..=0x30ff).contains(&cp)
        || (0xac00..=0xd7a3).contains(&cp)
    {
        return 2;
    }
    c.width().unwrap_or(0)
}

/// DEC Special Graphics (`ESC ( 0`) box-drawing character table.
#[inline]
fn map_dec_special(c: char) -> char {
    match c {
        '`' => '◆',
        'a' => '▒',
        'b' => '␉',
        'c' => '␌',
        'd' => '␍',
        'e' => '␊',
        'f' => '°',
        'g' => '±',
        'h' => '␤',
        'i' => '␋',
        'j' => '┘',
        'k' => '┐',
        'l' => '┌',
        'm' => '└',
        'n' => '┼',
        'o' => '⎺',
        'p' => '⎻',
        'q' => '─',
        'r' => '⎼',
        's' => '⎽',
        't' => '├',
        'u' => '┤',
        'v' => '┴',
        'w' => '┬',
        'x' => '│',
        'y' => '≤',
        'z' => '≥',
        '{' => 'π',
        '|' => '≠',
        '}' => '£',
        '~' => '·',
        other => other,
    }
}

/// Test-only helper ensuring `Term` tracks palette count cleanly.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::vt::parser::{Callbacks, Parser};

    struct Noop;
    impl Callbacks for Noop {}

    #[test]
    fn ascii_fast_path_wraps_and_scrolls() {
        let mut term = Term::new(TermConfig::default(), 3, 5);
        let mut parser = Parser::new();
        parser.advance(&mut term, b"abcdefghijkl\r\nxyz", &mut Noop);
        assert_eq!(term.grid().history_size(), 1);
        assert_eq!(
            term.bounds_to_string(Point::new(Line(-1), Column(0)), Point::new(Line(2), Column(4))),
            "abcdefghijkl\nxyz"
        );
    }

    #[test]
    fn reflow_preserves_wrapped_text_and_marks() {
        let mut term = Term::new(TermConfig::default(), 4, 8);
        let mut parser = Parser::new();
        term.set_active_mark(Some((7, mark_raw::INPUT)));
        parser.advance(&mut term, b"hello world!", &mut Noop);
        term.set_active_mark(None);
        term.resize(4, 20);
        assert_eq!(
            term.bounds_to_string(Point::new(Line(0), Column(0)), Point::new(Line(0), Column(19))),
            "hello world!"
        );
        assert_eq!(term.grid().row(Line(0)).cell_mark(0), Some((7, mark_raw::INPUT)));
        assert_eq!(term.grid().row(Line(0)).cell_mark(11), Some((7, mark_raw::INPUT)));
    }

    #[test]
    fn cpr_da_xtversion_and_cell_size_reply_inline() {
        struct Cap(Vec<Vec<u8>>);
        impl Callbacks for Cap {
            fn reply(&mut self, bytes: &[u8]) {
                self.0.push(bytes.to_vec());
            }
            fn window_size(&self) -> WindowSize {
                WindowSize { num_lines: 30, num_cols: 100, cell_width: 10, cell_height: 20 }
            }
        }
        let mut term = Term::new(TermConfig::default(), 30, 100);
        let mut parser = Parser::new();
        let mut cap = Cap(Vec::new());
        parser.advance(&mut term, b"\x1b[5;12H\x1b[6n\x1b[c\x1b[>q\x1b[16t", &mut cap);
        assert_eq!(cap.0[0], b"\x1b[5;12R");
        assert_eq!(cap.0[1], b"\x1b[?62;22c");
        assert!(cap.0[2].starts_with(b"\x1bP>|lumen "));
        assert_eq!(cap.0[3], b"\x1b[6;20;10t");
    }

    #[test]
    fn fast_char_width_matches_unicode_width() {
        for cp in 0u32..=0x10ffff {
            if let Some(ch) = char::from_u32(cp) {
                assert_eq!(fast_char_width(ch), ch.width().unwrap_or(0), "mismatch at U+{cp:04X}");
            }
        }
    }
}
