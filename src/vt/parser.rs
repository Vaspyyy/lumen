//! Single-pass SIMD VT100/xterm/Kitty escape sequence parser.
//!
//! Eliminates separate pre-scan passes by dispatching OSC 133/777/9 marks, OSC 7 CWD,
//! Kitty graphics `APC G`, XTVERSION, `CSI 16 t`, CPR, DA1/DA2, and OSC color queries
//! directly inline while bulk-writing printable ASCII via AVX2 / SSE2 / SWAR scanning.

use std::fmt::Write as _;
use std::path::PathBuf;

use base64::Engine;

use super::cell::{COLOR_COUNT, Flags, Hyperlink, NamedColor, PackedColor, VteRgb};
use super::term::{Charset, CursorShape, CursorStyle, Osc52, Term, TermEvent, TermMode, WindowSize};

const MAX_PARAMS: usize = 32;
const MAX_OSC_BYTES: usize = 256 * 1024;
const MAX_APC_BYTES: usize = 4 << 20;

/// Callbacks invoked synchronously on the PTY reader thread while advancing bytes.
pub trait Callbacks {
    /// Immediate response to write back to the PTY (CPR, DA, OSC color query, XTVERSION, CSI 16 t).
    fn reply(&mut self, _bytes: &[u8]) {}
    /// UI-facing terminal event (title, bell, OSC 52 clipboard, CWD).
    fn event(&mut self, _event: TermEvent) {}
    /// Raw OSC payload for lumen-handled sequences (`133;...`, `777;notify;...`, `9;...`).
    /// `end_pos` is the byte offset immediately after the OSC terminator inside the current `advance` slice.
    fn osc_mark(&mut self, _term: &mut Term, _payload: &[u8], _end_pos: usize) {}
    /// Raw Kitty graphics command payload (`ESC _ G <payload> ESC \`).
    /// Return `true` to yield from `Parser::advance` immediately after this command so the caller
    /// can decode outside the terminal lock and apply at the exact cursor position.
    fn apc_graphics(&mut self, _term: &mut Term, _payload: &[u8]) -> bool {
        false
    }
    /// Called when an active command mark sees cursor movement that may move upward.
    fn cursor_moved_up(&mut self) {}
    /// Theme palette lookup used to answer OSC 4/10/11/12 queries directly on the PTY thread.
    fn palette_color(&self, _index: usize) -> VteRgb {
        VteRgb::default()
    }
    /// Current terminal pixel/cell geometry for `CSI 14/16/18 t`.
    fn window_size(&self) -> WindowSize {
        WindowSize::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Esc,
    EscIntermediate(u8),
    Csi,
    Osc,
    OscEsc,
    ApcStart,
    ApcGraphics,
    ApcGraphicsEsc,
    IgnoreString,
    IgnoreStringEsc,
}

/// Stateful streaming VT parser paired 1:1 with a [`Term`].
pub struct Parser {
    state: State,
    /// CSI numeric parameters (flat array storing both `;` params and `:` subparams).
    params: [u16; MAX_PARAMS],
    /// Bit `i` is set if `params[i]` started after `:` (subparameter of the preceding param).
    subparam_mask: u32,
    param_count: usize,
    cur_param: u16,
    has_cur_param: bool,
    cur_is_sub: bool,
    csi_private: u8,
    csi_intermediate: u8,
    csi_overflow: bool,
    osc_buf: Vec<u8>,
    osc_overflow: bool,
    apc_buf: Vec<u8>,
    apc_overflow: bool,
    /// Partial multi-byte UTF-8 sequence carried across PTY reads.
    utf8_buf: [u8; 4],
    utf8_len: u8,
    utf8_expected: u8,
    /// Cached AVX2 availability so `advance()` checks one boolean.
    #[cfg(target_arch = "x86_64")]
    has_avx2: bool,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            params: [0; MAX_PARAMS],
            subparam_mask: 0,
            param_count: 0,
            cur_param: 0,
            has_cur_param: false,
            cur_is_sub: false,
            csi_private: 0,
            csi_intermediate: 0,
            csi_overflow: false,
            osc_buf: Vec::with_capacity(256),
            osc_overflow: false,
            apc_buf: Vec::new(),
            apc_overflow: false,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_expected: 0,
            #[cfg(target_arch = "x86_64")]
            has_avx2: std::is_x86_feature_detected!("avx2"),
        }
    }

    /// Parses `input` into `term`, invoking `cb` inline for queries, marks, and graphics.
    /// Returns the number of bytes consumed (`< input.len()` only when `cb.apc_graphics` returns `true`).
    pub fn advance(&mut self, term: &mut Term, input: &[u8], cb: &mut impl Callbacks) -> usize {
        let mut i = 0;
        let len = input.len();
        while i < len {
            if self.state == State::Ground {
                // Finish any partial UTF-8 sequence carried from the previous read.
                if self.utf8_expected > 0 {
                    i += self.feed_utf8_cont(term, &input[i..]);
                    continue;
                }
                let b = input[i];
                if (0x20..=0x7e).contains(&b) {
                    let run = self.scan_ascii(&input[i..]);
                    if term.can_fast_ascii() {
                        term.write_ascii_run(&input[i..i + run]);
                    } else {
                        for &ch in &input[i..i + run] {
                            term.put_char(ch as char);
                        }
                    }
                    i += run;
                    // Inline CR / LF loop so multi-line ASCII output never re-dispatches slowly.
                    while i < len {
                        match input[i] {
                            b'\r' => {
                                term.carriage_return();
                                i += 1;
                            },
                            b'\n' => {
                                term.linefeed();
                                if term.mode.contains(TermMode::LINE_FEED_NEW_LINE) {
                                    term.carriage_return();
                                }
                                i += 1;
                            },
                            _ => break,
                        }
                    }
                    continue;
                }
                if b == 0x1b {
                    self.state = State::Esc;
                    i += 1;
                    continue;
                }
                if b >= 0x80 {
                    i += self.feed_utf8_lead(term, &input[i..]);
                    continue;
                }
                self.exec_c0(term, b, cb);
                i += 1;
                continue;
            }

            match self.state {
                State::Ground => unreachable!(),
                State::Esc => {
                    let b = input[i];
                    i += 1;
                    match b {
                        b'[' => {
                            self.reset_csi();
                            self.state = State::Csi;
                        },
                        b']' => {
                            self.osc_buf.clear();
                            self.osc_overflow = false;
                            self.state = State::Osc;
                        },
                        b'_' => {
                            self.state = State::ApcStart;
                        },
                        b'P' | b'X' | b'^' => {
                            self.state = State::IgnoreString;
                        },
                        b'(' | b')' | b'*' | b'+' | b'#' | b' ' | b'%' => {
                            self.state = State::EscIntermediate(b);
                        },
                        b'7' => {
                            term.save_cursor();
                            self.state = State::Ground;
                        },
                        b'8' => {
                            let before = term.cursor.point.line;
                            term.restore_cursor();
                            if term.cursor.point.line < before {
                                cb.cursor_moved_up();
                            }
                            self.state = State::Ground;
                        },
                        b'D' => {
                            term.linefeed();
                            self.state = State::Ground;
                        },
                        b'E' => {
                            term.linefeed();
                            term.carriage_return();
                            self.state = State::Ground;
                        },
                        b'H' => {
                            term.set_tab_stop();
                            self.state = State::Ground;
                        },
                        b'M' => {
                            term.reverse_index();
                            cb.cursor_moved_up();
                            self.state = State::Ground;
                        },
                        b'c' => {
                            term.reset_state();
                            cb.cursor_moved_up();
                            self.state = State::Ground;
                        },
                        b'=' => {
                            term.mode.insert(TermMode::APP_KEYPAD);
                            self.state = State::Ground;
                        },
                        b'>' => {
                            term.mode.remove(TermMode::APP_KEYPAD);
                            self.state = State::Ground;
                        },
                        b'\\' => self.state = State::Ground,
                        0x1b => self.state = State::Esc,
                        _ => self.state = State::Ground,
                    }
                },
                State::EscIntermediate(inter) => {
                    let b = input[i];
                    i += 1;
                    match inter {
                        b'(' => {
                            term.cursor.charsets[0] = if b == b'0' { Charset::SpecialGraphics } else { Charset::Ascii }
                        },
                        b')' => {
                            term.cursor.charsets[1] = if b == b'0' { Charset::SpecialGraphics } else { Charset::Ascii }
                        },
                        b'#' if b == b'8' => {
                            // DECALN screen alignment test: fill with 'E'.
                            let rows = term.screen_lines();
                            let cols = term.columns();
                            for r in 0..rows {
                                let row = term.grid_mut().row_mut(super::cell::Line(r as i32));
                                row.reset(PackedColor::BG);
                                for cell in &mut row.cells {
                                    cell.c = b'E' as u32;
                                }
                                row.occ = cols as u16;
                            }
                        },
                        _ => {},
                    }
                    self.state = State::Ground;
                },
                State::Csi => {
                    i += self.feed_csi(term, &input[i..], cb);
                },
                State::Osc => {
                    let rest = &input[i..];
                    if let Some(pos) = memchr::memchr2(0x07, 0x1b, rest) {
                        self.push_osc(&rest[..pos]);
                        let term_byte = rest[pos];
                        i += pos + 1;
                        if term_byte == 0x07 {
                            self.dispatch_osc(term, b"\x07", i, cb);
                            self.state = State::Ground;
                        } else {
                            self.state = State::OscEsc;
                        }
                    } else {
                        self.push_osc(rest);
                        i = len;
                    }
                },
                State::OscEsc => {
                    let b = input[i];
                    if b == b'\\' {
                        i += 1;
                        self.dispatch_osc(term, b"\x1b\\", i, cb);
                        self.state = State::Ground;
                    } else {
                        // Interrupted OSC: discard and treat previous ESC as starting a new sequence.
                        self.osc_buf.clear();
                        self.state = State::Esc;
                    }
                },
                State::ApcStart => {
                    if input[i] == b'G' {
                        i += 1;
                        self.apc_buf.clear();
                        self.apc_overflow = false;
                        self.state = State::ApcGraphics;
                    } else {
                        self.state = State::IgnoreString;
                    }
                },
                State::ApcGraphics => {
                    let rest = &input[i..];
                    if let Some(pos) = memchr::memchr(0x1b, rest) {
                        self.push_apc(&rest[..pos]);
                        i += pos + 1;
                        self.state = State::ApcGraphicsEsc;
                    } else {
                        self.push_apc(rest);
                        i = len;
                    }
                },
                State::ApcGraphicsEsc => {
                    if input[i] == b'\\' {
                        i += 1;
                        let mut yield_now = false;
                        if !self.apc_overflow {
                            let payload = std::mem::take(&mut self.apc_buf);
                            yield_now = cb.apc_graphics(term, &payload);
                            self.apc_buf = payload;
                            self.apc_buf.clear();
                            if self.apc_buf.capacity() > 64 * 1024 {
                                self.apc_buf.shrink_to(16 * 1024);
                            }
                        } else {
                            self.apc_buf.clear();
                        }
                        self.state = State::Ground;
                        if yield_now {
                            return i;
                        }
                    } else {
                        self.apc_buf.clear();
                        self.state = State::Esc;
                    }
                },
                State::IgnoreString => {
                    let rest = &input[i..];
                    if let Some(pos) = memchr::memchr(0x1b, rest) {
                        i += pos + 1;
                        self.state = State::IgnoreStringEsc;
                    } else {
                        i = len;
                    }
                },
                State::IgnoreStringEsc => {
                    if input[i] == b'\\' {
                        i += 1;
                        self.state = State::Ground;
                    } else {
                        self.state = State::Esc;
                    }
                },
            }
        }
        i
    }

    #[inline]
    fn scan_ascii(&self, bytes: &[u8]) -> usize {
        #[cfg(target_arch = "x86_64")]
        {
            if self.has_avx2 && bytes.len() >= 32 {
                // SAFETY: Runtime check `self.has_avx2` verified AVX2 support.
                return unsafe { scan_ascii_avx2(bytes) };
            }
            if bytes.len() >= 16 {
                // SAFETY: SSE2 is baseline on all x86_64 targets.
                return unsafe { scan_ascii_sse2(bytes) };
            }
        }
        scan_ascii_scalar(bytes)
    }

    #[inline]
    fn exec_c0(&mut self, term: &mut Term, b: u8, cb: &mut impl Callbacks) {
        match b {
            0x07 => cb.event(TermEvent::Bell),
            0x08 => term.backspace(),
            0x09 => term.tab(1),
            0x0a..=0x0c => {
                term.linefeed();
                if term.mode.contains(TermMode::LINE_FEED_NEW_LINE) {
                    term.carriage_return();
                }
            },
            0x0d => term.carriage_return(),
            0x0e => term.cursor.active_charset = 1,
            0x0f => term.cursor.active_charset = 0,
            _ => {},
        }
    }

    fn feed_utf8_lead(&mut self, term: &mut Term, bytes: &[u8]) -> usize {
        // Bulk-scan up to the next C0 control byte (`< 0x20`) or DEL (`0x7f`) so UTF-8 runs
        // validate once via SIMD `std::str::from_utf8` instead of once per character.
        let mut end = 0;
        while end < bytes.len() {
            let b = bytes[end];
            if b < 0x20 || b == 0x7f {
                break;
            }
            end += 1;
        }
        let slice = &bytes[..end];
        match std::str::from_utf8(slice) {
            Ok(s) => {
                term.write_utf8_run(s);
                return end;
            },
            Err(e) if e.valid_up_to() > 0 => {
                let valid = e.valid_up_to();
                // SAFETY: `from_utf8` verified `slice[..valid]` is valid UTF-8.
                let s = unsafe { std::str::from_utf8_unchecked(&slice[..valid]) };
                term.write_utf8_run(s);
                return valid;
            },
            Err(e) => {
                if let Some(bad_len) = e.error_len() {
                    term.put_char('\u{fffd}');
                    return bad_len.max(1);
                }
            },
        }
        // Incomplete trailing UTF-8 sequence at the end of `bytes`.
        let first = bytes[0];
        let expected = if first & 0xe0 == 0xc0 {
            2
        } else if first & 0xf0 == 0xe0 {
            3
        } else if first & 0xf8 == 0xf0 {
            4
        } else {
            term.put_char('\u{fffd}');
            return 1;
        };
        self.utf8_buf[0] = first;
        self.utf8_len = 1;
        self.utf8_expected = expected as u8;
        1 + self.feed_utf8_cont(term, &bytes[1..])
    }

    fn feed_utf8_cont(&mut self, term: &mut Term, bytes: &[u8]) -> usize {
        let mut consumed = 0;
        while consumed < bytes.len() && self.utf8_len < self.utf8_expected {
            let b = bytes[consumed];
            if b & 0xc0 != 0x80 {
                // Invalid continuation byte: emit replacement and let caller re-read `b`.
                self.utf8_len = 0;
                self.utf8_expected = 0;
                term.put_char('\u{fffd}');
                return consumed;
            }
            self.utf8_buf[self.utf8_len as usize] = b;
            self.utf8_len += 1;
            consumed += 1;
        }
        if self.utf8_len == self.utf8_expected {
            let n = self.utf8_expected as usize;
            let ch = std::str::from_utf8(&self.utf8_buf[..n]).ok().and_then(|s| s.chars().next()).unwrap_or('\u{fffd}');
            self.utf8_len = 0;
            self.utf8_expected = 0;
            term.put_char(ch);
        }
        consumed
    }

    #[inline]
    fn reset_csi(&mut self) {
        self.param_count = 0;
        self.subparam_mask = 0;
        self.cur_param = 0;
        self.has_cur_param = false;
        self.cur_is_sub = false;
        self.csi_private = 0;
        self.csi_intermediate = 0;
        self.csi_overflow = false;
    }

    #[inline]
    fn push_csi_param(&mut self, val: u16, is_sub: bool) {
        if self.param_count < MAX_PARAMS {
            let idx = self.param_count;
            self.params[idx] = val;
            if is_sub {
                self.subparam_mask |= 1 << idx;
            }
            self.param_count += 1;
        } else {
            self.csi_overflow = true;
        }
    }

    #[inline]
    fn feed_csi(&mut self, term: &mut Term, bytes: &[u8], cb: &mut impl Callbacks) -> usize {
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            i += 1;
            match b {
                b'0'..=b'9' => {
                    self.cur_param = self.cur_param.saturating_mul(10).saturating_add(u16::from(b - b'0'));
                    self.has_cur_param = true;
                },
                b';' => {
                    self.push_csi_param(self.cur_param, self.cur_is_sub);
                    self.cur_param = 0;
                    self.has_cur_param = false;
                    self.cur_is_sub = false;
                },
                b':' => {
                    self.push_csi_param(self.cur_param, self.cur_is_sub);
                    self.cur_param = 0;
                    self.has_cur_param = false;
                    self.cur_is_sub = true;
                },
                b'?' | b'>' | b'<' | b'=' => {
                    if self.param_count == 0 && !self.has_cur_param && self.csi_private == 0 {
                        self.csi_private = b;
                    } else {
                        self.csi_overflow = true;
                    }
                },
                0x20..=0x2f => {
                    self.csi_intermediate = b;
                },
                0x40..=0x7e => {
                    if self.has_cur_param || self.param_count > 0 || self.cur_is_sub {
                        self.push_csi_param(self.cur_param, self.cur_is_sub);
                    }
                    self.state = State::Ground;
                    if !self.csi_overflow {
                        self.dispatch_csi(term, b, cb);
                    }
                    return i;
                },
                0x1b => {
                    self.state = State::Esc;
                    return i;
                },
                0x18 | 0x1a => {
                    self.state = State::Ground;
                    return i;
                },
                0x00..=0x1f => self.exec_c0(term, b, cb),
                0x7f => {},
                _ => {
                    self.state = State::Ground;
                    return i;
                },
            }
        }
        i
    }

    #[inline]
    fn param_or(&self, idx: usize, default: u16) -> u16 {
        if idx < self.param_count {
            let v = self.params[idx];
            if v == 0 { default } else { v }
        } else {
            default
        }
    }

    #[inline]
    fn param_raw(&self, idx: usize) -> u16 {
        if idx < self.param_count { self.params[idx] } else { 0 }
    }

    #[inline]
    fn is_sub(&self, idx: usize) -> bool {
        idx < MAX_PARAMS && (self.subparam_mask & (1 << idx)) != 0
    }

    #[inline]
    fn dispatch_csi(&mut self, term: &mut Term, final_byte: u8, cb: &mut impl Callbacks) {
        // SGR (`m`) is by far the hottest CSI sequence: fast-path it first.
        if final_byte == b'm' && self.csi_private == 0 && self.csi_intermediate == 0 {
            self.dispatch_sgr(term);
            return;
        }
        match (self.csi_private, self.csi_intermediate, final_byte) {
            (0, 0, b'A') => {
                term.move_up(self.param_or(0, 1) as usize);
                cb.cursor_moved_up();
            },
            (0, 0, b'B' | b'e') => term.move_down(self.param_or(0, 1) as usize),
            (0, 0, b'C' | b'a') => term.move_forward(self.param_or(0, 1) as usize),
            (0, 0, b'D') => term.move_backward(self.param_or(0, 1) as usize),
            (0, 0, b'E') => {
                term.move_down(self.param_or(0, 1) as usize);
                term.carriage_return();
            },
            (0, 0, b'F') => {
                term.move_up(self.param_or(0, 1) as usize);
                term.carriage_return();
                cb.cursor_moved_up();
            },
            (0, 0, b'G' | b'`') => term.goto_col(self.param_or(0, 1).saturating_sub(1) as usize),
            (0, 0, b'H' | b'f') => {
                let before = term.cursor.point.line;
                let row = self.param_or(0, 1).saturating_sub(1) as i32;
                let col = self.param_or(1, 1).saturating_sub(1) as usize;
                term.goto(row, col);
                if term.cursor.point.line < before {
                    cb.cursor_moved_up();
                }
            },
            (0, 0, b'd') => {
                let before = term.cursor.point.line;
                term.goto_line(self.param_or(0, 1).saturating_sub(1) as i32);
                if term.cursor.point.line < before {
                    cb.cursor_moved_up();
                }
            },
            (0, 0, b'J') => term.clear_screen(self.param_raw(0)),
            (0, 0, b'K') => term.clear_line(self.param_raw(0)),
            (0, 0, b'X') => term.erase_chars(self.param_or(0, 1) as usize),
            (0, 0, b'@') => term.insert_blank(self.param_or(0, 1) as usize),
            (0, 0, b'P') => term.delete_chars(self.param_or(0, 1) as usize),
            (0, 0, b'L') => term.insert_blank_lines(self.param_or(0, 1) as usize),
            (0, 0, b'M') => term.delete_lines(self.param_or(0, 1) as usize),
            (0, 0, b'S') => {
                let (s, e) = (term.scroll_region.start, term.scroll_region.end);
                let bg = term.cursor.template.bg;
                term.scroll_up_region(s, e, self.param_or(0, 1) as usize, bg);
            },
            (0, 0, b'T') => {
                let (s, e) = (term.scroll_region.start, term.scroll_region.end);
                let bg = term.cursor.template.bg;
                term.scroll_down_region(s, e, self.param_or(0, 1) as usize, bg);
            },
            (0, 0, b'r') => {
                let top = self.param_or(0, 1) as usize;
                let bot = (self.param_count >= 2 && self.params[1] > 0).then(|| self.params[1] as usize);
                term.set_scrolling_region(top, bot);
                cb.cursor_moved_up();
            },
            (0, 0, b'I') => term.tab(self.param_or(0, 1) as usize),
            (0, 0, b'Z') => term.back_tab(self.param_or(0, 1) as usize),
            (0, 0, b'g') => term.clear_tab_stop(self.param_raw(0)),
            (0, 0, b's') => term.save_cursor(),
            (0, 0, b'u') => {
                let before = term.cursor.point.line;
                term.restore_cursor();
                if term.cursor.point.line < before {
                    cb.cursor_moved_up();
                }
            },
            (0, 0, b'b') => {
                // REP: repeat preceding graphic character.
                if let Some(ch) = term.last_char {
                    let count = (self.param_or(0, 1) as usize).min(term.columns() * term.screen_lines());
                    for _ in 0..count {
                        term.put_char(ch);
                    }
                }
            },
            (0, 0, b'h') => {
                for &p in &self.params[..self.param_count] {
                    match p {
                        4 => term.mode.insert(TermMode::INSERT),
                        20 => term.mode.insert(TermMode::LINE_FEED_NEW_LINE),
                        _ => {},
                    }
                }
            },
            (0, 0, b'l') => {
                for &p in &self.params[..self.param_count] {
                    match p {
                        4 => term.mode.remove(TermMode::INSERT),
                        20 => term.mode.remove(TermMode::LINE_FEED_NEW_LINE),
                        _ => {},
                    }
                }
            },
            (b'?', 0, b'h') => self.set_dec_modes(term, true, cb),
            (b'?', 0, b'l') => self.set_dec_modes(term, false, cb),
            (0, b' ', b'q') => {
                let style = match self.param_raw(0) {
                    0 => None,
                    1 => Some(CursorStyle { shape: CursorShape::Block, blinking: true }),
                    2 => Some(CursorStyle { shape: CursorShape::Block, blinking: false }),
                    3 => Some(CursorStyle { shape: CursorShape::Underline, blinking: true }),
                    4 => Some(CursorStyle { shape: CursorShape::Underline, blinking: false }),
                    5 => Some(CursorStyle { shape: CursorShape::Beam, blinking: true }),
                    6 => Some(CursorStyle { shape: CursorShape::Beam, blinking: false }),
                    _ => return,
                };
                if term.set_cursor_style(style) {
                    cb.event(TermEvent::CursorBlinkingChange);
                }
            },
            (0, b'!', b'p') => term.soft_reset(),
            // DA1: VT220 with ANSI color (kitty icat waits for this shape).
            (0, 0, b'c') if self.param_raw(0) == 0 => cb.reply(b"\x1b[?62;22c"),
            // DA2
            (b'>', 0, b'c') if self.param_raw(0) == 0 => cb.reply(b"\x1b[>0;80;0c"),
            // XTVERSION
            (b'>', 0, b'q') if self.param_raw(0) == 0 => {
                let mut reply = String::with_capacity(32);
                let _ = write!(reply, "\x1bP>|lumen {}\x1b\\", env!("CARGO_PKG_VERSION"));
                cb.reply(reply.as_bytes());
            },
            // DSR / CPR
            (0, 0, b'n') => match self.param_raw(0) {
                5 => cb.reply(b"\x1b[0n"),
                6 => {
                    let row = if term.mode.contains(TermMode::ORIGIN) {
                        (term.cursor.point.line.0 - term.scroll_region.start as i32).max(0) + 1
                    } else {
                        term.cursor.point.line.0 + 1
                    };
                    let col = term.cursor.point.column.0 + 1;
                    let mut buf = [0u8; 32];
                    let n = fmt_cpr(&mut buf, row as usize, col);
                    cb.reply(&buf[..n]);
                },
                _ => {},
            },
            // DECRQM (DEC private mode query)
            (b'?', b'$', b'p') => {
                let mode = self.param_raw(0);
                let status = dec_mode_status(term, mode);
                let mut reply = String::with_capacity(20);
                let _ = write!(reply, "\x1b[?{mode};{status}$y");
                cb.reply(reply.as_bytes());
            },
            // Window / text area / cell size reports + title stack
            (0, 0, b't') => match self.param_raw(0) {
                14 => {
                    let ws = cb.window_size();
                    let h = u32::from(ws.num_lines) * u32::from(ws.cell_height);
                    let w = u32::from(ws.num_cols) * u32::from(ws.cell_width);
                    let reply = format!("\x1b[4;{h};{w}t");
                    cb.reply(reply.as_bytes());
                },
                16 => {
                    let ws = cb.window_size();
                    let reply = format!("\x1b[6;{};{}t", ws.cell_height, ws.cell_width);
                    cb.reply(reply.as_bytes());
                },
                18 => {
                    let reply = format!("\x1b[8;{};{}t", term.screen_lines(), term.columns());
                    cb.reply(reply.as_bytes());
                },
                22 => term.push_title(),
                23 => {
                    if let Some(title) = term.pop_title() {
                        if title.is_empty() {
                            cb.event(TermEvent::ResetTitle);
                        } else {
                            cb.event(TermEvent::Title(title));
                        }
                    }
                },
                _ => {},
            },
            // Kitty keyboard protocol
            (b'>', 0, b'u') => term.push_kitty_flags(self.param_raw(0) as u8),
            (b'<', 0, b'u') => term.pop_kitty_flags(self.param_or(0, 1) as usize),
            (b'?', 0, b'u') => {
                let flags = term.kitty_flags();
                let reply = format!("\x1b[?{flags}u");
                cb.reply(reply.as_bytes());
            },
            (b'=', 0, b'u') => term.set_kitty_flags(self.param_raw(0) as u8, self.param_or(1, 1)),
            _ => {},
        }
    }

    fn set_dec_modes(&self, term: &mut Term, enable: bool, cb: &mut impl Callbacks) {
        for &p in &self.params[..self.param_count] {
            match p {
                1 => term.mode.set(TermMode::APP_CURSOR, enable),
                6 => {
                    term.mode.set(TermMode::ORIGIN, enable);
                    term.goto(0, 0);
                },
                7 => term.mode.set(TermMode::LINE_WRAP, enable),
                12 => {
                    let before = term.mode.contains(TermMode::CURSOR_BLINKING);
                    term.mode.set(TermMode::CURSOR_BLINKING, enable);
                    if before != enable {
                        cb.event(TermEvent::CursorBlinkingChange);
                    }
                },
                25 => term.mode.set(TermMode::SHOW_CURSOR, enable),
                47 | 1047 => term.swap_alt(enable),
                1000 => term.mode.set(TermMode::MOUSE_REPORT_CLICK, enable),
                1002 => term.mode.set(TermMode::MOUSE_DRAG, enable),
                1003 => term.mode.set(TermMode::MOUSE_MOTION, enable),
                1004 => term.mode.set(TermMode::FOCUS_IN_OUT, enable),
                1006 => term.mode.set(TermMode::SGR_MOUSE, enable),
                1007 => term.mode.set(TermMode::ALTERNATE_SCROLL, enable),
                1042 => term.mode.set(TermMode::URGENCY_HINTS, enable),
                1048 => {
                    if enable {
                        term.save_cursor();
                    } else {
                        term.restore_cursor();
                    }
                },
                1049 => term.swap_alt(enable),
                2004 => term.mode.set(TermMode::BRACKETED_PASTE, enable),
                2026 => term.mode.set(TermMode::SYNC_UPDATE, enable),
                _ => {},
            }
        }
    }

    #[inline]
    fn dispatch_sgr(&self, term: &mut Term) {
        let count = self.param_count;
        if count == 0 {
            reset_sgr(term);
            return;
        }
        let mut i = 0;
        while i < count {
            let p = self.params[i];
            match p {
                0 => reset_sgr(term),
                1 => term.cursor.template.flags.insert(Flags::BOLD),
                2 => term.cursor.template.flags.insert(Flags::DIM),
                3 => term.cursor.template.flags.insert(Flags::ITALIC),
                4 => {
                    term.cursor.template.flags.remove(Flags::ALL_UNDERLINES);
                    let style = if i + 1 < count && self.is_sub(i + 1) {
                        i += 1;
                        self.params[i]
                    } else {
                        1
                    };
                    match style {
                        0 => {},
                        1 => term.cursor.template.flags.insert(Flags::UNDERLINE),
                        2 => term.cursor.template.flags.insert(Flags::DOUBLE_UNDERLINE),
                        3 => term.cursor.template.flags.insert(Flags::UNDERCURL),
                        4 => term.cursor.template.flags.insert(Flags::DOTTED_UNDERLINE),
                        5 => term.cursor.template.flags.insert(Flags::DASHED_UNDERLINE),
                        _ => term.cursor.template.flags.insert(Flags::UNDERLINE),
                    }
                },
                5 | 6 => term.cursor.template.flags.insert(Flags::BLINK),
                7 => term.cursor.template.flags.insert(Flags::INVERSE),
                8 => term.cursor.template.flags.insert(Flags::HIDDEN),
                9 => term.cursor.template.flags.insert(Flags::STRIKEOUT),
                21 => {
                    term.cursor.template.flags.remove(Flags::ALL_UNDERLINES);
                    term.cursor.template.flags.insert(Flags::DOUBLE_UNDERLINE);
                },
                22 => term.cursor.template.flags.remove(Flags::BOLD | Flags::DIM),
                23 => term.cursor.template.flags.remove(Flags::ITALIC),
                24 => term.cursor.template.flags.remove(Flags::ALL_UNDERLINES),
                25 => term.cursor.template.flags.remove(Flags::BLINK),
                27 => term.cursor.template.flags.remove(Flags::INVERSE),
                28 => term.cursor.template.flags.remove(Flags::HIDDEN),
                29 => term.cursor.template.flags.remove(Flags::STRIKEOUT),
                30..=37 => term.cursor.template.fg = PackedColor::indexed((p - 30) as u8),
                38 => {
                    if let Some((color, consumed)) = self.parse_ext_color(i) {
                        term.cursor.template.fg = color;
                        i += consumed;
                    }
                },
                39 => term.cursor.template.fg = PackedColor::FG,
                40..=47 => term.cursor.template.bg = PackedColor::indexed((p - 40) as u8),
                48 => {
                    if let Some((color, consumed)) = self.parse_ext_color(i) {
                        term.cursor.template.bg = color;
                        i += consumed;
                    }
                },
                49 => term.cursor.template.bg = PackedColor::BG,
                58 => {
                    if let Some((color, consumed)) = self.parse_ext_color(i) {
                        term.cursor.underline_color = Some(color);
                        i += consumed;
                    }
                },
                59 => term.cursor.underline_color = None,
                90..=97 => term.cursor.template.fg = PackedColor::indexed((p - 90 + 8) as u8),
                100..=107 => term.cursor.template.bg = PackedColor::indexed((p - 100 + 8) as u8),
                _ => {},
            }
            i += 1;
            // Skip any trailing unrecognized subparameters attached to `p`.
            while i < count && self.is_sub(i) {
                i += 1;
            }
        }
    }

    #[inline]
    fn parse_ext_color(&self, start: usize) -> Option<(PackedColor, usize)> {
        let count = self.param_count;
        if start + 1 >= count {
            return None;
        }
        let colon = self.is_sub(start + 1);
        match self.params[start + 1] {
            5 => {
                if start + 2 < count {
                    Some((PackedColor::indexed((self.params[start + 2] & 0xff) as u8), 2))
                } else {
                    None
                }
            },
            2 => {
                // ITU T.416 colon form (`38:2:cs:r:g:b`) has an optional colorspace slot.
                if colon && start + 5 < count && self.is_sub(start + 5) {
                    let r = self.params[start + 3].min(255) as u8;
                    let g = self.params[start + 4].min(255) as u8;
                    let b = self.params[start + 5].min(255) as u8;
                    Some((PackedColor::spec(r, g, b), 5))
                } else if start + 4 < count {
                    let r = self.params[start + 2].min(255) as u8;
                    let g = self.params[start + 3].min(255) as u8;
                    let b = self.params[start + 4].min(255) as u8;
                    Some((PackedColor::spec(r, g, b), 4))
                } else {
                    None
                }
            },
            _ => None,
        }
    }

    #[inline]
    fn push_osc(&mut self, data: &[u8]) {
        if self.osc_overflow {
            return;
        }
        if self.osc_buf.len() + data.len() > MAX_OSC_BYTES {
            self.osc_overflow = true;
            self.osc_buf.clear();
        } else {
            self.osc_buf.extend_from_slice(data);
        }
    }

    #[inline]
    fn push_apc(&mut self, data: &[u8]) {
        if self.apc_overflow {
            return;
        }
        if self.apc_buf.len() + data.len() > MAX_APC_BYTES {
            self.apc_overflow = true;
            self.apc_buf.clear();
        } else {
            self.apc_buf.extend_from_slice(data);
        }
    }

    fn dispatch_osc(&mut self, term: &mut Term, terminator: &[u8], end_pos: usize, cb: &mut impl Callbacks) {
        if self.osc_overflow {
            self.osc_overflow = false;
            return;
        }
        let payload = std::mem::take(&mut self.osc_buf);
        // Fast check for lumen-owned prompt marks and notifications (`133;`, `777;notify;`, `9;`).
        if payload.starts_with(b"133;") || payload.starts_with(b"777;notify;") || payload.starts_with(b"9;") {
            cb.osc_mark(term, &payload, end_pos);
            self.osc_buf = payload;
            self.osc_buf.clear();
            return;
        }
        let (cmd, rest) = match memchr::memchr(b';', &payload) {
            Some(pos) => (&payload[..pos], Some(&payload[pos + 1..])),
            None => (payload.as_slice(), None),
        };
        match cmd {
            b"0" | b"2" => {
                if let Some(rest) = rest
                    && let Ok(text) = std::str::from_utf8(rest)
                {
                    if text.is_empty() {
                        term.current_title = None;
                        cb.event(TermEvent::ResetTitle);
                    } else {
                        term.current_title = Some(text.to_string());
                        cb.event(TermEvent::Title(text.to_string()));
                    }
                }
            },
            b"4" => {
                if let Some(rest) = rest
                    && let Ok(text) = std::str::from_utf8(rest)
                {
                    let mut parts = text.split(';');
                    while let (Some(idx_s), Some(spec)) = (parts.next(), parts.next()) {
                        if let Ok(index) = idx_s.parse::<usize>()
                            && index < 256
                        {
                            if spec == "?" {
                                let rgb = term.colors[index].unwrap_or_else(|| cb.palette_color(index));
                                reply_osc_color(cb, 4, Some(index), rgb, terminator);
                            } else if let Some(rgb) = parse_xcolor(spec) {
                                term.set_color(index, Some(rgb));
                            }
                        }
                    }
                }
            },
            b"10" | b"11" | b"12" => {
                let first = match cmd {
                    b"10" => 0usize,
                    b"11" => 1,
                    _ => 2,
                };
                const SLOTS: [NamedColor; 3] = [NamedColor::Foreground, NamedColor::Background, NamedColor::Cursor];
                if let Some(rest) = rest
                    && let Ok(text) = std::str::from_utf8(rest)
                {
                    for (offset, spec) in text.split(';').enumerate() {
                        let slot_i = first + offset;
                        if slot_i >= SLOTS.len() {
                            break;
                        }
                        let slot = SLOTS[slot_i] as usize;
                        if spec == "?" {
                            let rgb = term.colors[slot].unwrap_or_else(|| cb.palette_color(slot));
                            reply_osc_color(cb, 10 + slot_i, None, rgb, terminator);
                        } else if let Some(rgb) = parse_xcolor(spec) {
                            term.set_color(slot, Some(rgb));
                        }
                    }
                }
            },
            b"104" => match rest {
                None | Some(b"") => {
                    for idx in 0..256 {
                        term.set_color(idx, None);
                    }
                },
                Some(rest) => {
                    if let Ok(text) = std::str::from_utf8(rest) {
                        for s in text.split(';') {
                            if let Ok(idx) = s.parse::<usize>()
                                && idx < 256
                            {
                                term.set_color(idx, None);
                            }
                        }
                    }
                },
            },
            b"110" => term.set_color(NamedColor::Foreground as usize, None),
            b"111" => term.set_color(NamedColor::Background as usize, None),
            b"112" => term.set_color(NamedColor::Cursor as usize, None),
            b"7" => {
                if let Some(rest) = rest
                    && let Ok(text) = std::str::from_utf8(rest)
                    && let Some(path) = parse_osc7_path(text)
                    && term.osc7_cwd.as_ref() != Some(&path)
                {
                    term.osc7_cwd = Some(path.clone());
                    cb.event(TermEvent::Cwd(path));
                }
            },
            b"8" => {
                if let Some(rest) = rest
                    && let Ok(text) = std::str::from_utf8(rest)
                    && let Some((params, uri)) = text.split_once(';')
                {
                    if uri.is_empty() {
                        term.set_hyperlink(None);
                    } else {
                        let id = params
                            .split(':')
                            .find_map(|kv| kv.strip_prefix("id="))
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        term.set_hyperlink(Some(Hyperlink { id, uri: uri.to_string() }));
                    }
                }
            },
            b"52" => {
                if let Some(rest) = rest
                    && let Some(sep) = memchr::memchr(b';', rest)
                {
                    let target = rest[..sep].first().copied().unwrap_or(b'c');
                    let data = &rest[sep + 1..];
                    if data == b"?" {
                        if matches!(term.config.osc52, Osc52::OnlyPaste | Osc52::CopyPaste) {
                            cb.event(TermEvent::ClipboardLoad(target));
                        }
                    } else if matches!(term.config.osc52, Osc52::OnlyCopy | Osc52::CopyPaste)
                        && let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(data)
                        && let Ok(text) = String::from_utf8(decoded)
                    {
                        cb.event(TermEvent::ClipboardStore(target, text));
                    }
                }
            },
            _ => {},
        }
        self.osc_buf = payload;
        self.osc_buf.clear();
        if self.osc_buf.capacity() > 16 * 1024 {
            self.osc_buf.shrink_to(256);
        }
    }
}

#[inline]
fn reset_sgr(term: &mut Term) {
    let mark_part = term.cursor.template.mark_part;
    term.cursor.template = super::cell::Cell::BLANK;
    term.cursor.template.mark_part = mark_part;
    term.cursor.underline_color = None;
}

fn dec_mode_status(term: &Term, mode: u16) -> u8 {
    let check = |flag: TermMode| if term.mode.contains(flag) { 1 } else { 2 };
    match mode {
        1 => check(TermMode::APP_CURSOR),
        6 => check(TermMode::ORIGIN),
        7 => check(TermMode::LINE_WRAP),
        12 => check(TermMode::CURSOR_BLINKING),
        25 => check(TermMode::SHOW_CURSOR),
        47 | 1047 | 1049 => check(TermMode::ALT_SCREEN),
        1000 => check(TermMode::MOUSE_REPORT_CLICK),
        1002 => check(TermMode::MOUSE_DRAG),
        1003 => check(TermMode::MOUSE_MOTION),
        1004 => check(TermMode::FOCUS_IN_OUT),
        1006 => check(TermMode::SGR_MOUSE),
        1007 => check(TermMode::ALTERNATE_SCROLL),
        2004 => check(TermMode::BRACKETED_PASTE),
        2026 => check(TermMode::SYNC_UPDATE),
        _ => 0,
    }
}

fn reply_osc_color(cb: &mut impl Callbacks, code: usize, index: Option<usize>, rgb: VteRgb, term: &[u8]) {
    let mut out = Vec::with_capacity(40);
    let _ = std::io::Write::write_all(&mut out, b"\x1b]");
    let mut header = String::with_capacity(32);
    match index {
        Some(idx) => {
            let _ =
                write!(header, "{code};{idx};rgb:{0:02x}{0:02x}/{1:02x}{1:02x}/{2:02x}{2:02x}", rgb.r, rgb.g, rgb.b);
        },
        None => {
            let _ = write!(header, "{code};rgb:{0:02x}{0:02x}/{1:02x}{1:02x}/{2:02x}{2:02x}", rgb.r, rgb.g, rgb.b);
        },
    }
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(term);
    cb.reply(&out);
}

fn parse_xcolor(spec: &str) -> Option<VteRgb> {
    if let Some(rest) = spec.strip_prefix("rgb:") {
        let mut parts = rest.split('/');
        let comp = |s: &str| -> Option<u8> {
            let v = u16::from_str_radix(s, 16).ok()?;
            Some(match s.len() {
                1 => (v as u8) * 17,
                2 => v as u8,
                3 => (v >> 4) as u8,
                4 => (v >> 8) as u8,
                _ => return None,
            })
        };
        let (r, g, b) = (comp(parts.next()?)?, comp(parts.next()?)?, comp(parts.next()?)?);
        return (parts.next().is_none()).then_some(VteRgb { r, g, b });
    }
    if let Some(hex) = spec.strip_prefix('#') {
        return match hex.len() {
            6 => {
                let n = u32::from_str_radix(hex, 16).ok()?;
                Some(VteRgb { r: (n >> 16) as u8, g: (n >> 8) as u8, b: n as u8 })
            },
            12 => Some(VteRgb {
                r: u8::from_str_radix(&hex[0..2], 16).ok()?,
                g: u8::from_str_radix(&hex[4..6], 16).ok()?,
                b: u8::from_str_radix(&hex[8..10], 16).ok()?,
            }),
            _ => None,
        };
    }
    None
}

fn parse_osc7_path(uri: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let rest = uri.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let decoded = crate::links::percent_decode(&rest[slash..])?;
    (!decoded.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&decoded)))
}

#[inline]
fn fmt_cpr(buf: &mut [u8; 32], row: usize, col: usize) -> usize {
    buf[0] = 0x1b;
    buf[1] = b'[';
    let mut n = 2;
    n += write_usize(&mut buf[n..], row);
    buf[n] = b';';
    n += 1;
    n += write_usize(&mut buf[n..], col);
    buf[n] = b'R';
    n + 1
}

#[inline]
fn write_usize(buf: &mut [u8], mut v: usize) -> usize {
    let mut tmp = [0u8; 20];
    let mut len = 0;
    loop {
        tmp[len] = b'0' + (v % 10) as u8;
        len += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for j in 0..len {
        buf[j] = tmp[len - 1 - j];
    }
    len
}

#[inline]
fn scan_ascii_scalar(bytes: &[u8]) -> usize {
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !(0x20..=0x7e).contains(&b) {
            break;
        }
        i += 1;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn scan_ascii_avx2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::*;
    let lo = _mm256_set1_epi8(0x1f);
    let hi = _mm256_set1_epi8(0x7f);
    let mut i = 0;
    let ptr = bytes.as_ptr();
    while i + 32 <= bytes.len() {
        // SAFETY: `i + 32 <= bytes.len()`, unaligned 256-bit load is safe.
        let v = unsafe { _mm256_loadu_si256(ptr.add(i).cast()) };
        let ok = _mm256_and_si256(_mm256_cmpgt_epi8(v, lo), _mm256_cmpgt_epi8(hi, v));
        let mask = _mm256_movemask_epi8(ok) as u32;
        if mask != u32::MAX {
            return i + (!mask).trailing_zeros() as usize;
        }
        i += 32;
    }
    i + scan_ascii_scalar(&bytes[i..])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn scan_ascii_sse2(bytes: &[u8]) -> usize {
    use std::arch::x86_64::*;
    let lo = _mm_set1_epi8(0x1f);
    let hi = _mm_set1_epi8(0x7f);
    let mut i = 0;
    let ptr = bytes.as_ptr();
    while i + 16 <= bytes.len() {
        // SAFETY: `i + 16 <= bytes.len()`, unaligned 128-bit load is safe.
        let v = unsafe { _mm_loadu_si128(ptr.add(i).cast()) };
        let ok = _mm_and_si128(_mm_cmpgt_epi8(v, lo), _mm_cmpgt_epi8(hi, v));
        let mask = _mm_movemask_epi8(ok) as u32;
        if mask != 0xffff {
            return i + (!mask).trailing_zeros() as usize;
        }
        i += 16;
    }
    i + scan_ascii_scalar(&bytes[i..])
}

#[allow(dead_code)]
const _: usize = COLOR_COUNT;
