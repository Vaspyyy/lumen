//! Terminal text selection (simple, semantic word, whole lines, and rectangular block).

use super::cell::{Column, Flags, Line, Point, Side};
use super::grid::Grid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionType {
    Simple,
    Block,
    Semantic,
    Lines,
}

/// Ordered inclusive selection bounds computed from anchor + moving end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionRange {
    pub start: Point,
    pub end: Point,
    pub is_block: bool,
}

impl SelectionRange {
    #[inline]
    pub fn contains(&self, point: Point) -> bool {
        if self.is_block {
            point.line >= self.start.line
                && point.line <= self.end.line
                && point.column >= self.start.column
                && point.column <= self.end.column
        } else {
            point >= self.start && point <= self.end
        }
    }
}

#[derive(Clone, Debug)]
pub struct Selection {
    pub ty: SelectionType,
    anchor: (Point, Side),
    end: (Point, Side),
}

impl Selection {
    pub fn new(ty: SelectionType, point: Point, side: Side) -> Self {
        Self { ty, anchor: (point, side), end: (point, side) }
    }

    pub fn update(&mut self, point: Point, side: Side) {
        self.end = (point, side);
    }

    pub fn shift_up(&mut self, lines: i32, topmost: Line) {
        self.anchor.0.line = (self.anchor.0.line - lines).max(topmost);
        self.end.0.line = (self.end.0.line - lines).max(topmost);
    }

    /// Resolves ordered inclusive `(start, end)` grid points for rendering and extraction.
    pub fn to_range(&self, grid: &Grid, semantic_escape_chars: &str) -> Option<SelectionRange> {
        let cols = grid.columns();
        if cols == 0 {
            return None;
        }
        let last_col = Column(cols - 1);
        let top = grid.topmost_line();
        let bot = grid.bottommost_line();
        let clamp = |p: Point| Point::new(Line(p.line.0.clamp(top.0, bot.0)), Column(p.column.0.min(last_col.0)));

        let (a_pt, a_side) = (clamp(self.anchor.0), self.anchor.1);
        let (b_pt, b_side) = (clamp(self.end.0), self.end.1);

        match self.ty {
            SelectionType::Simple => {
                let (mut start, start_side, mut end, end_side) =
                    if (a_pt, a_side == Side::Right) <= (b_pt, b_side == Side::Right) {
                        (a_pt, a_side, b_pt, b_side)
                    } else {
                        (b_pt, b_side, a_pt, a_side)
                    };
                if start == end && start_side == end_side {
                    return None;
                }
                if start_side == Side::Right {
                    if start.column < last_col {
                        start.column.0 += 1;
                    } else if start.line < bot {
                        start.line.0 += 1;
                        start.column = Column(0);
                    } else {
                        return None;
                    }
                }
                if end_side == Side::Left {
                    if end.column.0 > 0 {
                        end.column.0 -= 1;
                    } else if end.line > top {
                        end.line.0 -= 1;
                        end.column = last_col;
                    } else {
                        return None;
                    }
                }
                if start > end {
                    return None;
                }
                Some(SelectionRange { start, end, is_block: false })
            },
            SelectionType::Block => {
                let min_line = a_pt.line.min(b_pt.line);
                let max_line = a_pt.line.max(b_pt.line);
                let (min_col, max_col) =
                    if a_pt.column <= b_pt.column { (a_pt.column, b_pt.column) } else { (b_pt.column, a_pt.column) };
                if a_pt == b_pt && a_side == b_side {
                    return None;
                }
                Some(SelectionRange {
                    start: Point::new(min_line, min_col),
                    end: Point::new(max_line, max_col),
                    is_block: true,
                })
            },
            SelectionType::Lines => {
                let (mut start_line, mut end_line) =
                    if a_pt.line <= b_pt.line { (a_pt.line, b_pt.line) } else { (b_pt.line, a_pt.line) };
                while start_line > top && grid.row(start_line - 1).is_wrapped() {
                    start_line -= 1;
                }
                while end_line < bot && grid.row(end_line).is_wrapped() {
                    end_line += 1;
                }
                Some(SelectionRange {
                    start: Point::new(start_line, Column(0)),
                    end: Point::new(end_line, last_col),
                    is_block: false,
                })
            },
            SelectionType::Semantic => {
                let (start_a, end_a) = expand_word(grid, a_pt, semantic_escape_chars);
                let (start_b, end_b) = expand_word(grid, b_pt, semantic_escape_chars);
                Some(SelectionRange { start: start_a.min(start_b), end: end_a.max(end_b), is_block: false })
            },
        }
    }
}

fn expand_word(grid: &Grid, at: Point, sep: &str) -> (Point, Point) {
    let row = grid.row(at.line);
    let cols = row.cells.len();
    let mut col = at.column.0.min(cols.saturating_sub(1));
    if row.cells[col].flags.contains(Flags::WIDE_CHAR_SPACER) && col > 0 {
        col -= 1;
    }
    let ch = row.cells[col].ch();
    let is_sep = |c: char| sep.contains(c) || c == '\0';
    let target_sep = is_sep(ch);

    let mut left = col;
    while left > 0 {
        let prev = row.cells[left - 1];
        if prev.flags.contains(Flags::WIDE_CHAR_SPACER) {
            left -= 1;
            continue;
        }
        if is_sep(prev.ch()) != target_sep {
            break;
        }
        left -= 1;
    }
    let mut right = col;
    if row.cells[right].flags.contains(Flags::WIDE_CHAR) && right + 1 < cols {
        right += 1;
    }
    while right + 1 < cols {
        let next = row.cells[right + 1];
        if next.flags.contains(Flags::WIDE_CHAR_SPACER) {
            right += 1;
            continue;
        }
        if is_sep(next.ch()) != target_sep {
            break;
        }
        right += 1;
        if next.flags.contains(Flags::WIDE_CHAR) && right + 1 < cols {
            right += 1;
        }
    }
    (Point::new(at.line, Column(left)), Point::new(at.line, Column(right)))
}
