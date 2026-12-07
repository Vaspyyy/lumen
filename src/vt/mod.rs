//! Pure-Rust SIMD VT parser and compact 16-byte cell-grid terminal engine.

pub mod cell;
pub mod grid;
pub mod parser;
pub mod selection;
pub mod term;

pub use cell::{
    COLOR_COUNT, Cell, Color, Column, Flags, ImageCell, Line, Match, NamedColor, Overrides, PackedColor, Point, Scroll,
    Side, VteRgb, extra_flag, mark_raw,
};
pub use parser::{Callbacks, Parser};
pub use selection::{Selection, SelectionType};
pub use term::{CursorShape, CursorStyle, Osc52, Term, TermConfig, TermEvent, TermMode, WindowSize};
