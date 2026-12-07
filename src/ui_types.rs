//! Lightweight geometry, color, windowing, and input primitives replacing `gpui` types.
#![allow(dead_code)]

use std::ffi::OsString;
use std::ops::{Add, AddAssign, Div, Mul, Neg, Sub, SubAssign};

/// Logical pixel coordinate or extent.
#[derive(Clone, Copy, Debug, Default, PartialEq, PartialOrd)]
pub struct Pixels(pub f32);

#[inline]
pub const fn px(value: f32) -> Pixels {
    Pixels(value)
}

impl From<Pixels> for f32 {
    #[inline]
    fn from(value: Pixels) -> f32 {
        value.0
    }
}

impl From<f32> for Pixels {
    #[inline]
    fn from(value: f32) -> Pixels {
        Pixels(value)
    }
}

impl Pixels {
    #[inline]
    pub fn max(self, other: Pixels) -> Pixels {
        Pixels(self.0.max(other.0))
    }

    #[inline]
    pub fn min(self, other: Pixels) -> Pixels {
        Pixels(self.0.min(other.0))
    }

    #[inline]
    pub fn round(self) -> Pixels {
        Pixels(self.0.round())
    }

    #[inline]
    pub fn floor(self) -> Pixels {
        Pixels(self.0.floor())
    }

    #[inline]
    pub fn ceil(self) -> Pixels {
        Pixels(self.0.ceil())
    }
}

impl Add for Pixels {
    type Output = Pixels;
    #[inline]
    fn add(self, rhs: Pixels) -> Pixels {
        Pixels(self.0 + rhs.0)
    }
}

impl AddAssign for Pixels {
    #[inline]
    fn add_assign(&mut self, rhs: Pixels) {
        self.0 += rhs.0;
    }
}

impl Sub for Pixels {
    type Output = Pixels;
    #[inline]
    fn sub(self, rhs: Pixels) -> Pixels {
        Pixels(self.0 - rhs.0)
    }
}

impl SubAssign for Pixels {
    #[inline]
    fn sub_assign(&mut self, rhs: Pixels) {
        self.0 -= rhs.0;
    }
}

impl Mul<f32> for Pixels {
    type Output = Pixels;
    #[inline]
    fn mul(self, rhs: f32) -> Pixels {
        Pixels(self.0 * rhs)
    }
}

impl Div<f32> for Pixels {
    type Output = Pixels;
    #[inline]
    fn div(self, rhs: f32) -> Pixels {
        Pixels(self.0 / rhs)
    }
}

impl Div<Pixels> for Pixels {
    type Output = f32;
    #[inline]
    fn div(self, rhs: Pixels) -> f32 {
        self.0 / rhs.0
    }
}

impl Neg for Pixels {
    type Output = Pixels;
    #[inline]
    fn neg(self) -> Pixels {
        Pixels(-self.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point<T> {
    pub x: T,
    pub y: T,
}

#[inline]
pub const fn point<T>(x: T, y: T) -> Point<T> {
    Point { x, y }
}

impl<T: Add<Output = T>> Add for Point<T> {
    type Output = Point<T>;
    #[inline]
    fn add(self, rhs: Point<T>) -> Point<T> {
        Point { x: self.x + rhs.x, y: self.y + rhs.y }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size<T> {
    pub width: T,
    pub height: T,
}

#[inline]
pub const fn size<T>(width: T, height: T) -> Size<T> {
    Size { width, height }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bounds<T> {
    pub origin: Point<T>,
    pub size: Size<T>,
}

impl<T: Copy + Add<Output = T> + Sub<Output = T> + PartialOrd> Bounds<T> {
    #[inline]
    pub const fn new(origin: Point<T>, size: Size<T>) -> Self {
        Self { origin, size }
    }

    #[inline]
    pub fn from_corners(top_left: Point<T>, bottom_right: Point<T>) -> Self {
        Self {
            origin: top_left,
            size: Size { width: bottom_right.x - top_left.x, height: bottom_right.y - top_left.y },
        }
    }

    #[inline]
    pub fn left(self) -> T {
        self.origin.x
    }

    #[inline]
    pub fn top(self) -> T {
        self.origin.y
    }

    #[inline]
    pub fn right(self) -> T {
        self.origin.x + self.size.width
    }

    #[inline]
    pub fn bottom(self) -> T {
        self.origin.y + self.size.height
    }

    #[inline]
    pub fn bottom_right(self) -> Point<T> {
        Point { x: self.right(), y: self.bottom() }
    }

    #[inline]
    pub fn contains(self, p: Point<T>) -> bool {
        p.x >= self.origin.x && p.x < self.right() && p.y >= self.origin.y && p.y < self.bottom()
    }
}

impl Bounds<Pixels> {
    #[inline]
    pub fn as_array(self) -> [f32; 4] {
        [self.origin.x.0, self.origin.y.0, self.size.width.0, self.size.height.0]
    }

    #[inline]
    pub fn as_clip(self) -> [f32; 4] {
        [self.left().0, self.top().0, self.right().0, self.bottom().0]
    }

    #[inline]
    pub fn intersect(self, other: Self) -> Self {
        let x0 = self.left().0.max(other.left().0);
        let y0 = self.top().0.max(other.top().0);
        let x1 = self.right().0.min(other.right().0).max(x0);
        let y1 = self.bottom().0.min(other.bottom().0).max(y0);
        Bounds::new(point(px(x0), px(y0)), size(px(x1 - x0), px(y1 - y0)))
    }
}

/// Straight-alpha RGBA with components in `0.0..=1.0`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rgba {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Rgba {
    #[inline]
    pub fn pack_u32(self) -> u32 {
        let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
        to_u8(self.r) | (to_u8(self.g) << 8) | (to_u8(self.b) << 16) | (to_u8(self.a) << 24)
    }

    #[inline]
    pub fn from_u8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a: a as f32 / 255.0 }
    }
}

#[inline]
pub fn pack_rgba_u8(r: u8, g: u8, b: u8, a: u8) -> u32 {
    u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16) | (u32::from(a) << 24)
}

#[inline]
pub fn rgba(hex: u32) -> Rgba {
    Rgba {
        r: ((hex >> 24) & 0xff) as f32 / 255.0,
        g: ((hex >> 16) & 0xff) as f32 / 255.0,
        b: ((hex >> 8) & 0xff) as f32 / 255.0,
        a: (hex & 0xff) as f32 / 255.0,
    }
}

/// HSLA color stored alongside normalized values so config and UI equality stay identical.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Hsla {
    pub h: f32,
    pub s: f32,
    pub l: f32,
    pub a: f32,
}

impl Hsla {
    #[inline]
    pub fn opacity(self, factor: f32) -> Self {
        Self { a: self.a * factor, ..self }
    }

    #[inline]
    pub fn to_rgba(self) -> Rgba {
        if self.s <= 0.0 {
            return Rgba { r: self.l, g: self.l, b: self.l, a: self.a };
        }
        let q = if self.l < 0.5 { self.l * (1.0 + self.s) } else { self.l + self.s - self.l * self.s };
        let p = 2.0 * self.l - q;
        let hue = |mut t: f32| {
            if t < 0.0 {
                t += 1.0;
            }
            if t > 1.0 {
                t -= 1.0;
            }
            if t < 1.0 / 6.0 {
                p + (q - p) * 6.0 * t
            } else if t < 0.5 {
                q
            } else if t < 2.0 / 3.0 {
                p + (q - p) * (2.0 / 3.0 - t) * 6.0
            } else {
                p
            }
        };
        Rgba { r: hue(self.h + 1.0 / 3.0), g: hue(self.h), b: hue(self.h - 1.0 / 3.0), a: self.a }
    }

    #[inline]
    pub fn pack_u32(self) -> u32 {
        self.to_rgba().pack_u32()
    }
}

impl From<Rgba> for Hsla {
    fn from(c: Rgba) -> Self {
        let max = c.r.max(c.g).max(c.b);
        let min = c.r.min(c.g).min(c.b);
        let l = (max + min) * 0.5;
        let d = max - min;
        if d <= 0.0 {
            return Hsla { h: 0.0, s: 0.0, l, a: c.a };
        }
        let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
        let mut h = if (max - c.r).abs() <= f32::EPSILON {
            (c.g - c.b) / d + if c.g < c.b { 6.0 } else { 0.0 }
        } else if (max - c.g).abs() <= f32::EPSILON {
            (c.b - c.r) / d + 2.0
        } else {
            (c.r - c.g) / d + 4.0
        };
        h /= 6.0;
        Hsla { h, s, l, a: c.a }
    }
}

#[inline]
pub const fn black() -> Hsla {
    Hsla { h: 0.0, s: 0.0, l: 0.0, a: 1.0 }
}

#[inline]
pub const fn white() -> Hsla {
    Hsla { h: 0.0, s: 0.0, l: 1.0, a: 1.0 }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tiling {
    pub top: bool,
    pub left: bool,
    pub bottom: bool,
    pub right: bool,
}

impl Tiling {
    pub const fn tiled() -> Self {
        Self { top: true, left: true, bottom: true, right: true }
    }

    pub const fn is_tiled(self) -> bool {
        self.top && self.left && self.bottom && self.right
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResizeEdge {
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowBackgroundAppearance {
    Opaque,
    Transparent,
    Blurred,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowDecorations {
    Server,
    Client,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorStyle {
    #[default]
    Arrow,
    IBeam,
    PointingHand,
    ResizeColumn,
    ResizeRow,
    ResizeUp,
    ResizeDown,
    ResizeLeft,
    ResizeRight,
    ResizeUpLeftDownRight,
    ResizeUpRightDownLeft,
    ClosedHand,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub platform: bool,
    pub function: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    Other(u32),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Keystroke {
    pub modifiers: Modifiers,
    pub key: String,
    pub key_char: Option<String>,
}

impl Keystroke {
    /// Parses a keystroke written like `"ctrl-shift-t"`, `"ctrl-T"`, `"ctrl--"`, or `"space"`.
    pub fn parse(input: &str) -> Result<Self, String> {
        if input.is_empty() {
            return Err("empty keystroke".into());
        }
        let mut modifiers = Modifiers::default();
        let mut rest = input;
        while let Some(dash) = rest.find('-') {
            // Trailing `--` means modifier followed by the literal `-` key.
            if dash == 0 {
                break;
            }
            let prefix = &rest[..dash];
            let matched = match prefix.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => {
                    modifiers.control = true;
                    true
                },
                "alt" | "opt" | "option" => {
                    modifiers.alt = true;
                    true
                },
                "shift" => {
                    modifiers.shift = true;
                    true
                },
                "super" | "cmd" | "win" | "meta" | "platform" => {
                    modifiers.platform = true;
                    true
                },
                "fn" | "function" => {
                    modifiers.function = true;
                    true
                },
                "secondary" => {
                    modifiers.control = true;
                    true
                },
                _ => false,
            };
            if !matched {
                return Err(format!("unknown modifier {prefix:?}"));
            }
            rest = &rest[dash + 1..];
            if rest.is_empty() {
                return Err(format!("missing key after {prefix:?}"));
            }
            if rest == "-" {
                break;
            }
        }
        let mut chars = rest.chars();
        let key = match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_ascii_uppercase() => {
                modifiers.shift = true;
                c.to_ascii_lowercase().to_string()
            },
            (Some(c), None) => c.to_string(),
            _ => match rest.to_ascii_lowercase().as_str() {
                "esc" => "escape".into(),
                "return" => "enter".into(),
                "del" => "delete".into(),
                other => other.to_string(),
            },
        };
        Ok(Keystroke { modifiers, key, key_char: None })
    }
}

/// Display environment carried across single-instance IPC and daemon display handoff.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GraphicalEnvironment {
    pub wayland_display: Option<OsString>,
    pub x11_display: Option<OsString>,
    pub xdg_runtime_dir: Option<OsString>,
    pub activation_token: Option<String>,
}

impl GraphicalEnvironment {
    pub fn apply_to(&self, command: &mut std::process::Command) {
        for (name, value) in [
            ("WAYLAND_DISPLAY", &self.wayland_display),
            ("DISPLAY", &self.x11_display),
            ("XDG_RUNTIME_DIR", &self.xdg_runtime_dir),
        ] {
            if let Some(val) = value {
                command.env(name, val);
            } else {
                command.env_remove(name);
            }
        }
    }
}
