//! Compact 16-byte terminal cell representation, packed colors, flags, and marks.

use bitflags::bitflags;

/// Total palette slots: 256 indexed colors + named colors (matching xterm / alacritty indices).
pub const COLOR_COUNT: usize = 269;

/// Named ANSI and terminal colors.
#[repr(u16)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum NamedColor {
    Black = 0,
    Red = 1,
    Green = 2,
    Yellow = 3,
    Blue = 4,
    Magenta = 5,
    Cyan = 6,
    White = 7,
    BrightBlack = 8,
    BrightRed = 9,
    BrightGreen = 10,
    BrightYellow = 11,
    BrightBlue = 12,
    BrightMagenta = 13,
    BrightCyan = 14,
    BrightWhite = 15,
    Foreground = 256,
    Background = 257,
    Cursor = 258,
    DimBlack = 259,
    DimRed = 260,
    DimGreen = 261,
    DimYellow = 262,
    DimBlue = 263,
    DimMagenta = 264,
    DimCyan = 265,
    DimWhite = 266,
    BrightForeground = 267,
    DimForeground = 268,
}

impl NamedColor {
    #[allow(dead_code)]
    #[inline]
    pub fn from_u16(v: u16) -> Option<Self> {
        match v {
            0 => Some(Self::Black),
            1 => Some(Self::Red),
            2 => Some(Self::Green),
            3 => Some(Self::Yellow),
            4 => Some(Self::Blue),
            5 => Some(Self::Magenta),
            6 => Some(Self::Cyan),
            7 => Some(Self::White),
            8 => Some(Self::BrightBlack),
            9 => Some(Self::BrightRed),
            10 => Some(Self::BrightGreen),
            11 => Some(Self::BrightYellow),
            12 => Some(Self::BrightBlue),
            13 => Some(Self::BrightMagenta),
            14 => Some(Self::BrightCyan),
            15 => Some(Self::BrightWhite),
            256 => Some(Self::Foreground),
            257 => Some(Self::Background),
            258 => Some(Self::Cursor),
            259 => Some(Self::DimBlack),
            260 => Some(Self::DimRed),
            261 => Some(Self::DimGreen),
            262 => Some(Self::DimYellow),
            263 => Some(Self::DimBlue),
            264 => Some(Self::DimMagenta),
            265 => Some(Self::DimCyan),
            266 => Some(Self::DimWhite),
            267 => Some(Self::BrightForeground),
            268 => Some(Self::DimForeground),
            _ => None,
        }
    }
}

/// Unpacked RGB triple for palette overrides and color queries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VteRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// Unpacked ANSI color for palette helpers.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    Named(NamedColor),
    Spec(VteRgb),
    Indexed(u8),
}

/// Dynamic palette overrides set by OSC 4/10/11/12.
#[derive(Clone)]
pub struct Overrides([Option<VteRgb>; COLOR_COUNT]);

impl Default for Overrides {
    fn default() -> Self {
        Self([None; COLOR_COUNT])
    }
}

impl std::ops::Index<usize> for Overrides {
    type Output = Option<VteRgb>;
    #[inline]
    fn index(&self, index: usize) -> &Self::Output {
        &self.0[index]
    }
}

impl std::ops::IndexMut<usize> for Overrides {
    #[inline]
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        &mut self.0[index]
    }
}

impl std::ops::Index<NamedColor> for Overrides {
    type Output = Option<VteRgb>;
    #[inline]
    fn index(&self, index: NamedColor) -> &Self::Output {
        &self.0[index as usize]
    }
}

impl std::ops::IndexMut<NamedColor> for Overrides {
    #[inline]
    fn index_mut(&mut self, index: NamedColor) -> &mut Self::Output {
        &mut self.0[index as usize]
    }
}

/// 4-byte packed terminal color stored inline inside [`Cell`].
///
/// Layout: top byte is the tag (`0` = Named, `1` = Indexed, `2` = Spec RGB),
/// lower 24 bits hold the slot index or `0xRRGGBB`.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackedColor(pub u32);

impl PackedColor {
    pub const TAG_NAMED: u32 = 0;
    pub const TAG_INDEXED: u32 = 1 << 24;
    pub const TAG_SPEC: u32 = 2 << 24;

    pub const FG: Self = Self::named(NamedColor::Foreground);
    pub const BG: Self = Self::named(NamedColor::Background);

    #[inline]
    pub const fn named(c: NamedColor) -> Self {
        Self(Self::TAG_NAMED | (c as u32))
    }

    #[inline]
    pub const fn indexed(i: u8) -> Self {
        Self(Self::TAG_INDEXED | (i as u32))
    }

    #[inline]
    pub const fn spec(r: u8, g: u8, b: u8) -> Self {
        Self(Self::TAG_SPEC | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32))
    }

    #[inline]
    pub const fn is_default_bg(self) -> bool {
        self.0 == Self::BG.0
    }

    #[inline]
    pub const fn tag(self) -> u32 {
        self.0 & 0xff00_0000
    }

    #[inline]
    pub const fn index(self) -> usize {
        (self.0 & 0x00ff_ffff) as usize
    }

    #[inline]
    pub const fn rgb_bytes(self) -> (u8, u8, u8) {
        (((self.0 >> 16) & 0xff) as u8, ((self.0 >> 8) & 0xff) as u8, (self.0 & 0xff) as u8)
    }

    #[allow(dead_code)]
    #[inline]
    pub fn unpack(self) -> Color {
        match self.tag() {
            Self::TAG_SPEC => {
                let (r, g, b) = self.rgb_bytes();
                Color::Spec(VteRgb { r, g, b })
            },
            Self::TAG_INDEXED => Color::Indexed((self.0 & 0xff) as u8),
            _ => Color::Named(NamedColor::from_u16((self.0 & 0xffff) as u16).unwrap_or(NamedColor::Foreground)),
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn from_color(c: Color) -> Self {
        match c {
            Color::Named(n) => Self::named(n),
            Color::Indexed(i) => Self::indexed(i),
            Color::Spec(rgb) => Self::spec(rgb.r, rgb.g, rgb.b),
        }
    }
}

bitflags! {
    /// Per-cell visual and layout attributes packed into 2 bytes.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Flags: u16 {
        const BOLD                    = 1 << 0;
        const DIM                     = 1 << 1;
        const ITALIC                  = 1 << 2;
        const UNDERLINE               = 1 << 3;
        const DOUBLE_UNDERLINE        = 1 << 4;
        const UNDERCURL               = 1 << 5;
        const DOTTED_UNDERLINE        = 1 << 6;
        const DASHED_UNDERLINE        = 1 << 7;
        const STRIKEOUT               = 1 << 8;
        const INVERSE                 = 1 << 9;
        const HIDDEN                  = 1 << 10;
        const WIDE_CHAR               = 1 << 11;
        const WIDE_CHAR_SPACER        = 1 << 12;
        const LEADING_WIDE_CHAR_SPACER = 1 << 13;
        const WRAPLINE                = 1 << 14;
        const BLINK                   = 1 << 15;
    }
}

impl Flags {
    pub const ALL_UNDERLINES: Self = Self::from_bits_truncate(
        Self::UNDERLINE.bits()
            | Self::DOUBLE_UNDERLINE.bits()
            | Self::UNDERCURL.bits()
            | Self::DOTTED_UNDERLINE.bits()
            | Self::DASHED_UNDERLINE.bits(),
    );
}

/// Inline OSC 133 mark kind stored in `Cell::mark_part` (zero heap allocations).
pub mod mark_raw {
    pub const NONE: u8 = 0;
    pub const PROMPT: u8 = 1;
    pub const INPUT: u8 = 2;
    /// Cleared by `forget_above(..., None, ...)`: no active prompt or input of this command stands above.
    pub const FULL_LEFT: u8 = 3;
    /// Cleared by `forget_above(..., Some(Part::Input), ...)`: prompt cells of this command may still stand above.
    pub const INPUT_LEFT: u8 = 4;

    pub const BIT_PROMPT: u8 = 1 << PROMPT;
    pub const BIT_INPUT: u8 = 1 << INPUT;
    pub const BIT_FULL_LEFT: u8 = 1 << FULL_LEFT;
    pub const BIT_INPUT_LEFT: u8 = 1 << INPUT_LEFT;
    /// Set on `Row::mark_mask` when at least one cell uses `RowExtra::mixed_marks` (different id than `row.mark_id`).
    pub const BIT_MIXED: u8 = 1 << 5;
}

/// Sparse side-table presence bits stored in `Cell::extra_flags`.
pub mod extra_flag {
    pub const HYPERLINK: u8 = 1 << 0;
    pub const IMAGE: u8 = 1 << 1;
    pub const ZEROWIDTH: u8 = 1 << 2;
    pub const UNDERLINE_COLOR: u8 = 1 << 3;
    pub const MIXED_MARK: u8 = 1 << 4;
}

/// A single terminal grid cell, tightly packed to 16 bytes for L1/L2 cache density.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub c: u32,
    pub fg: PackedColor,
    pub bg: PackedColor,
    pub flags: Flags,
    pub mark_part: u8,
    pub extra_flags: u8,
}

const _: () = assert!(std::mem::size_of::<Cell>() == 16);

impl Default for Cell {
    #[inline]
    fn default() -> Self {
        Self::BLANK
    }
}

impl Cell {
    pub const BLANK: Self = Self {
        c: b' ' as u32,
        fg: PackedColor::FG,
        bg: PackedColor::BG,
        flags: Flags::empty(),
        mark_part: mark_raw::NONE,
        extra_flags: 0,
    };

    #[inline]
    pub fn ch(self) -> char {
        char::from_u32(self.c).unwrap_or(' ')
    }

    #[inline]
    pub fn is_empty_for_clear(self) -> bool {
        (self.c == b' ' as u32 || self.c == 0)
            && self.bg.is_default_bg()
            && self.flags.is_empty()
            && self.extra_flags & (extra_flag::IMAGE | extra_flag::ZEROWIDTH) == 0
    }

    #[allow(dead_code)]
    #[inline]
    pub fn has_extra(self) -> bool {
        self.extra_flags != 0
    }
}

/// Inline Kitty image tile reference stored in [`super::grid::RowExtra`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageCell {
    pub placement: u32,
    pub col: u16,
    pub row: u16,
}

/// Interned OSC 8 hyperlink entry.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Hyperlink {
    pub id: Option<String>,
    pub uri: String,
}

/// 0-based grid column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Column(pub usize);

/// Signed grid line (`0..screen_lines` are on screen; `< 0` are scrollback history).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Line(pub i32);

impl std::ops::Add<i32> for Line {
    type Output = Line;
    #[inline]
    fn add(self, rhs: i32) -> Line {
        Line(self.0 + rhs)
    }
}

impl std::ops::Sub<i32> for Line {
    type Output = Line;
    #[inline]
    fn sub(self, rhs: i32) -> Line {
        Line(self.0 - rhs)
    }
}

impl std::ops::SubAssign<i32> for Line {
    #[inline]
    fn sub_assign(&mut self, rhs: i32) {
        self.0 -= rhs;
    }
}

impl std::ops::AddAssign<i32> for Line {
    #[inline]
    fn add_assign(&mut self, rhs: i32) {
        self.0 += rhs;
    }
}

/// Signed `(line, column)` location in the grid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Point {
    pub line: Line,
    pub column: Column,
}

impl Point {
    #[inline]
    pub const fn new(line: Line, column: Column) -> Self {
        Self { line, column }
    }
}

/// Left or right half of a cell (for selection anchors).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Side {
    #[default]
    Left,
    Right,
}

/// Scrollbar / viewport scroll motion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scroll {
    Delta(i32),
    PageUp,
    PageDown,
    Top,
    Bottom,
}

/// Inclusive range match for scrollback search.
pub type Match = std::ops::RangeInclusive<Point>;
