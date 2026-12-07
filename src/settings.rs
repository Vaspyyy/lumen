//! `lumen settings`: lumen's settings in a menu, in the terminal. Each change is
//! written to `lumen.toml` at once, and a running lumen takes it on as it does any
//! save of the file, so the window behind the menu shows it. What the file says
//! besides (your comments, the order, the settings the menu doesn't show) stays.

use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use toml_edit::DocumentMut;

use crate::config::{
    Clipboard, Config, Decorations, ImageFit, StartupMode, TabBar, TabFolder, TabPosition, Unfocused, expand_home,
};

pub const USAGE: &str = "\
SETTINGS
    lumen settings                      change lumen's settings in a menu; each change
                                        shows at once. /settings at a prompt opens it
";

/// Runs the command if `args` is one, and gives its exit status.
pub fn run(args: &[String]) -> Option<i32> {
    let (command, rest) = args.split_first()?;
    if command != "settings" {
        return None;
    }
    // the tab /settings opens closes when the menu ends: a reason it can't start waits
    let in_tab = rest.first().is_some_and(|flag| flag == "--in-tab");
    if let Some(extra) = rest.get(usize::from(in_tab)) {
        eprintln!("lumen: settings takes nothing more, not {extra:?} (see lumen --help)");
        return Some(2);
    }
    let fail = |why: String| {
        eprintln!("lumen: {why}");
        if in_tab {
            eprintln!("\nEnter closes this tab.");
            let _ = std::io::stdin().read_line(&mut String::new());
        }
        Some(1)
    };
    // SAFETY: isatty on the process's own descriptors
    if unsafe { libc::isatty(0) == 0 || libc::isatty(1) == 0 } {
        return fail(format!("settings needs a terminal; the settings are in {}", Config::path().display()));
    }
    let mut menu = match Menu::open() {
        Ok(menu) => menu,
        Err(why) => return fail(why),
    };
    let raw = match Raw::enter() {
        Ok(raw) => raw,
        Err(e) => return fail(format!("can't take the terminal for the menu: {e}")),
    };
    menu.run();
    drop(raw);
    Some(0)
}

/// What kind of value a setting has, and so how it is changed.
#[derive(Clone, Copy)]
enum Kind {
    Bool,
    /// One of these words.
    Choice(&'static [&'static str]),
    /// A number, changed in steps, kept between the two ends.
    Number {
        step: f64,
        min: f64,
        max: f64,
        decimals: usize,
    },
    /// Any text: a font's name.
    Text,
    /// `new_tab_folder`: current, home, `/`, or a folder typed in.
    Folder,
    /// A picture's file, typed in: none until one is.
    Picture,
}

/// What a setting is now.
#[derive(Clone, Debug, PartialEq)]
enum Value {
    Bool(bool),
    Number(f64),
    Text(String),
}

struct Item {
    /// The table the setting is in (`font`), or none for one at the top.
    table: Option<&'static str>,
    key: &'static str,
    label: &'static str,
    help: &'static str,
    kind: Kind,
    get: fn(&Config) -> Value,
}

/// A heading, or a setting under it.
enum Row {
    Heading(&'static str),
    Setting(Item),
}

fn rows() -> Vec<Row> {
    use Kind::*;
    use Row::{Heading, Setting};
    let item = |table, key, label, help, kind, get| Setting(Item { table, key, label, help, kind, get });
    vec![
        Heading("Tabs"),
        item(
            None,
            "new_tab_folder",
            "New tabs open in",
            "current: the folder of the tab you are in. Or home, /, or a folder you type in (Enter).",
            Folder,
            |c| Value::Text(c.new_tab_folder.written().to_string()),
        ),
        item(
            Some("tabs"),
            "bar",
            "Tab bar",
            "always; auto: only with two tabs or more; never. The keys for tabs work without it.",
            Choice(&["always", "auto", "never"]),
            |c| {
                Value::Text(
                    match c.tabs.bar {
                        TabBar::Always => "always",
                        TabBar::Auto => "auto",
                        TabBar::Never => "never",
                    }
                    .into(),
                )
            },
        ),
        item(
            Some("tabs"),
            "position",
            "Tab bar at the",
            "The top of the window or its bottom.",
            Choice(&["top", "bottom"]),
            |c| {
                Value::Text(
                    match c.tabs.position {
                        TabPosition::Top => "top",
                        TabPosition::Bottom => "bottom",
                    }
                    .into(),
                )
            },
        ),
        item(
            None,
            "launch",
            "Starting lumen again opens a",
            "What lumen does when you start it while one runs: a tab, a window, or a lumen of its own.",
            Choice(&["tab", "window", "process"]),
            |c| {
                Value::Text(
                    match c.launch {
                        crate::config::Launch::Tab => "tab",
                        crate::config::Launch::Window => "window",
                        crate::config::Launch::Process => "process",
                    }
                    .into(),
                )
            },
        ),
        item(
            None,
            "prewarm",
            "Start a shell ahead of time",
            "Keeps one shell started in the background, so that a new tab is there at once.",
            Bool,
            |c| Value::Bool(c.prewarm),
        ),
        Heading("Font"),
        item(
            Some("font"),
            "family",
            "Family",
            "The font's name. monospace is the system's fixed-width font. Enter to type one.",
            Text,
            |c| Value::Text(c.font.family.clone()),
        ),
        item(
            Some("font"),
            "size",
            "Size",
            "In points, as in your desktop's settings.",
            Number { step: 0.5, min: 4., max: 96., decimals: 1 },
            |c| Value::Number(c.font.size.into()),
        ),
        item(
            Some("font"),
            "line_height",
            "Line height",
            "Row height as a multiple of the font's: 1.2 gives the lines more air.",
            Number { step: 0.05, min: 0.8, max: 3., decimals: 2 },
            |c| Value::Number(c.font.line_height.into()),
        ),
        item(
            Some("font"),
            "ligatures",
            "Ligatures",
            "Letters a font joins into one sign, such as -> into an arrow, are joined.",
            Bool,
            |c| Value::Bool(c.font.ligatures),
        ),
        item(
            Some("font"),
            "weight",
            "Weight",
            "How heavy plain text is: 100 is thin, 400 regular, 900 black.",
            Number { step: 100., min: 100., max: 900., decimals: 0 },
            |c| Value::Number(c.font.weight.into()),
        ),
        item(
            Some("font"),
            "bold_weight",
            "Bold weight",
            "How heavy bold text is: 700 is the usual bold.",
            Number { step: 100., min: 100., max: 900., decimals: 0 },
            |c| Value::Number(c.font.bold_weight.into()),
        ),
        item(
            Some("font"),
            "letter_spacing",
            "Letter spacing",
            "Pixels between two characters, beyond the font's own: 1 gives them more air.",
            Number { step: 0.5, min: -5., max: 20., decimals: 1 },
            |c| Value::Number(c.font.letter_spacing.into()),
        ),
        item(
            Some("font"),
            "ui_size",
            "Size of lumen's own words",
            "The tabs, the notes and the search, in pixels.",
            Number { step: 0.5, min: 8., max: 18., decimals: 1 },
            |c| Value::Number(c.font.ui_size.into()),
        ),
        Heading("Window"),
        item(
            Some("window"),
            "decorations",
            "Frame",
            "lumen: round corners and a shadow. desktop: your desktop's title bar. none: nothing at all.",
            Choice(&["lumen", "desktop", "none"]),
            |c| {
                Value::Text(
                    match c.window.decorations {
                        Decorations::Lumen => "lumen",
                        Decorations::Desktop => "desktop",
                        Decorations::None => "none",
                    }
                    .into(),
                )
            },
        ),
        item(
            Some("window"),
            "opacity",
            "Opacity",
            "Of the background: 1 is solid, lower lets the desktop show through.",
            Number { step: 0.05, min: 0., max: 1., decimals: 2 },
            |c| Value::Number(c.window.opacity.into()),
        ),
        item(
            Some("window"),
            "blur",
            "Blur behind",
            "Blur what is behind a see-through window, where the desktop can.",
            Bool,
            |c| Value::Bool(c.window.blur),
        ),
        item(
            Some("window"),
            "padding",
            "Padding",
            "Space around a pane's text, in pixels. The file can set it across and down apart: { x = 10, y = 4 }.",
            Number { step: 1., min: 0., max: 200., decimals: 0 },
            |c| Value::Number(c.window.padding.x.into()),
        ),
        item(
            Some("window"),
            "dynamic_padding",
            "Text in the middle",
            "What a pane has beyond its last whole cell goes to both sides, not to the right and bottom.",
            Bool,
            |c| Value::Bool(c.window.dynamic_padding),
        ),
        item(
            Some("window"),
            "startup_mode",
            "New windows open",
            "As a window, maximized, or on the whole screen.",
            Choice(&["windowed", "maximized", "fullscreen"]),
            |c| {
                Value::Text(
                    match c.window.startup_mode {
                        StartupMode::Windowed => "windowed",
                        StartupMode::Maximized => "maximized",
                        StartupMode::Fullscreen => "fullscreen",
                    }
                    .into(),
                )
            },
        ),
        item(
            Some("window"),
            "corner_radius",
            "Corner roundness",
            "How round the corners of lumen's frame are, in pixels: 0 is square.",
            Number { step: 2., min: 0., max: 40., decimals: 0 },
            |c| Value::Number(c.window.corner_radius.into()),
        ),
        item(Some("window"), "shadow", "Shadow", "lumen's frame casts a shadow around the window.", Bool, |c| {
            Value::Bool(c.window.shadow)
        }),
        item(Some("window"), "border", "Border", "A thin line around lumen's frame.", Bool, |c| {
            Value::Bool(c.window.border)
        }),
        Heading("Background"),
        item(
            Some("window"),
            "background_image",
            "Picture",
            "A picture behind the text: Enter, then its file from / or ~/ (PNG, JPEG, WebP, GIF, BMP). r takes it away.",
            Picture,
            |c| Value::Text(c.window.background_image.clone().unwrap_or_else(|| "none".into())),
        ),
        item(
            Some("window"),
            "background_image_opacity",
            "Picture strength",
            "How much of the picture shows over the background's color: 1 is all of it.",
            Number { step: 0.05, min: 0., max: 1., decimals: 2 },
            |c| Value::Number(c.window.background_image_opacity.into()),
        ),
        item(
            Some("window"),
            "background_image_fit",
            "Picture fills",
            "cover: all of the window, cut to fit. contain: all of the picture. fill: stretched.",
            Choice(&["cover", "contain", "fill"]),
            |c| {
                Value::Text(
                    match c.window.background_image_fit {
                        ImageFit::Cover => "cover",
                        ImageFit::Contain => "contain",
                        ImageFit::Fill => "fill",
                    }
                    .into(),
                )
            },
        ),
        Heading("Panes"),
        item(
            Some("panes"),
            "dim_inactive",
            "Dim other panes",
            "How far the panes you aren't typing in step back: 0 not at all.",
            Number { step: 0.05, min: 0., max: 1., decimals: 2 },
            |c| Value::Number(c.panes.dim_inactive.into()),
        ),
        item(
            Some("panes"),
            "divider_width",
            "Line between panes",
            "Its width in pixels: 0 is none.",
            Number { step: 1., min: 0., max: 8., decimals: 0 },
            |c| Value::Number(c.panes.divider_width.into()),
        ),
        Heading("Cursor"),
        item(
            Some("cursor"),
            "style",
            "Shape",
            "A block, a thin beam, or a line under the character.",
            Choice(&["block", "beam", "underline"]),
            |c| {
                Value::Text(
                    match c.cursor.style {
                        crate::config::CursorShape::Block => "block",
                        crate::config::CursorShape::Beam => "beam",
                        crate::config::CursorShape::Underline => "underline",
                    }
                    .into(),
                )
            },
        ),
        item(Some("cursor"), "blink", "Blink", "The cursor dims and comes back.", Bool, |c| {
            Value::Bool(c.cursor.blink)
        }),
        item(
            Some("cursor"),
            "blink_interval",
            "Blink time",
            "Milliseconds the cursor is lit, and then dimmed.",
            Number { step: 50., min: 100., max: 5000., decimals: 0 },
            |c| Value::Number(c.cursor.blink_interval as f64),
        ),
        item(Some("cursor"), "rounded", "Round corners", "The cursor's corners are round, not square.", Bool, |c| {
            Value::Bool(c.cursor.rounded)
        }),
        item(Some("cursor"), "glow", "Glow", "The cursor gives off light.", Bool, |c| Value::Bool(c.cursor.glow)),
        item(Some("cursor"), "smooth", "Glide", "The cursor slides to where it goes instead of jumping.", Bool, |c| {
            Value::Bool(c.cursor.smooth)
        }),
        item(
            Some("cursor"),
            "unfocused",
            "In other panes",
            "The cursor of a pane you aren't typing in: hollow, the same shape, or none.",
            Choice(&["hollow", "same", "hidden"]),
            |c| {
                Value::Text(
                    match c.cursor.unfocused {
                        Unfocused::Hollow => "hollow",
                        Unfocused::Same => "same",
                        Unfocused::Hidden => "hidden",
                    }
                    .into(),
                )
            },
        ),
        item(
            Some("cursor"),
            "glow_strength",
            "Glow strength",
            "How bright the cursor's light is: 1 is lumen's own, 0 none.",
            Number { step: 0.1, min: 0., max: 3., decimals: 1 },
            |c| Value::Number(c.cursor.glow_strength.into()),
        ),
        item(
            Some("cursor"),
            "glow_size",
            "Glow size",
            "How far the cursor's light reaches: 1 is lumen's own.",
            Number { step: 0.1, min: 0.2, max: 4., decimals: 1 },
            |c| Value::Number(c.cursor.glow_size.into()),
        ),
        item(
            Some("cursor"),
            "glide_time",
            "Glide time",
            "Milliseconds the cursor takes to glide to its next cell.",
            Number { step: 10., min: 10., max: 1000., decimals: 0 },
            |c| Value::Number(c.cursor.glide_time as f64),
        ),
        item(
            Some("cursor"),
            "blink_dim",
            "Blink dims to",
            "How bright a blinking cursor is at its dimmest: 0 goes out.",
            Number { step: 0.05, min: 0., max: 1., decimals: 2 },
            |c| Value::Number(c.cursor.blink_dim.into()),
        ),
        item(
            Some("cursor"),
            "blink_fade",
            "Blink fade",
            "Milliseconds it takes to dim and to come back: 0 is at once.",
            Number { step: 20., min: 0., max: 1000., decimals: 0 },
            |c| Value::Number(c.cursor.blink_fade as f64),
        ),
        Heading("Behavior"),
        item(
            None,
            "copy_on_select",
            "Copy on select",
            "Selecting text copies it, as well as putting it in the middle-click selection.",
            Bool,
            |c| Value::Bool(c.copy_on_select),
        ),
        item(
            None,
            "notifications",
            "Notifications",
            "A program may post a notification on the desktop, for a tab you aren't looking at.",
            Bool,
            |c| Value::Bool(c.notifications),
        ),
        item(
            None,
            "scrollback",
            "Scrollback lines",
            "How many lines are kept above the screen.",
            Number { step: 1000., min: 0., max: 1_000_000., decimals: 0 },
            |c| Value::Number(c.scrollback as f64),
        ),
        item(
            Some("mouse"),
            "scroll_multiplier",
            "Wheel speed",
            "How far a turn of the mouse wheel scrolls: 2 is twice as far.",
            Number { step: 0.5, min: 0.1, max: 20., decimals: 1 },
            |c| Value::Number(c.mouse.scroll_multiplier.into()),
        ),
        item(
            Some("mouse"),
            "hide_while_typing",
            "Hide the pointer to type",
            "The mouse pointer goes out of sight while you type, until the mouse moves.",
            Bool,
            |c| Value::Bool(c.mouse.hide_while_typing),
        ),
        item(
            None,
            "clipboard",
            "Programs may",
            "What a program may do with the clipboard: copy to it, paste from it, both, or nothing.",
            Choice(&["copy", "paste", "both", "off"]),
            |c| {
                Value::Text(
                    match c.clipboard {
                        Clipboard::Copy => "copy",
                        Clipboard::Paste => "paste",
                        Clipboard::Both => "both",
                        Clipboard::Off => "off",
                    }
                    .into(),
                )
            },
        ),
        item(
            Some("pulse"),
            "enabled",
            "Machine load",
            "Show what pulse says: the light in the title bar, and what each tab uses.",
            Bool,
            |c| Value::Bool(c.pulse.enabled),
        ),
    ]
}

/// A line being typed: a font's name, a folder.
struct Typing {
    text: String,
}

struct Menu {
    rows: Vec<Row>,
    /// The file the settings are written to: a link's target, so that a link (into a
    /// folder of dotfiles, say) stays a link.
    path: PathBuf,
    /// The file as it was last read or written: one changed by hand since is read again
    /// before a change, so that the change doesn't write over it.
    text: String,
    doc: DocumentMut,
    /// The row the cursor is on: always a setting.
    at: usize,
    /// The first row on screen, for a list longer than the terminal.
    top: usize,
    typing: Option<Typing>,
    /// What the last change did, or why it didn't.
    said: Option<(String, bool)>,
    accent: (u8, u8, u8),
}

impl Menu {
    fn open() -> Result<Menu, String> {
        // the file a link points at, so that the link stays, also where it isn't made yet
        let path = followed(Config::path());
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("can't read {}: {e}", path.display())),
        };
        let doc = text
            .parse::<DocumentMut>()
            .map_err(|e| format!("{} isn't valid TOML, so the menu can't change it: {e}", path.display()))?;
        let accent = toml::from_str::<Config>(&text).unwrap_or_default().colors.accent;
        let rows = rows();
        let at = rows.iter().position(|row| matches!(row, Row::Setting(_))).unwrap_or(0);
        Ok(Menu { rows, path, text, doc, at, top: 0, typing: None, said: None, accent: (accent.0, accent.1, accent.2) })
    }

    fn run(&mut self) {
        let mut size = terminal_size();
        self.draw(size);
        loop {
            let mut pending = [libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 }];
            // SAFETY: poll on one descriptor this array holds
            let ready = unsafe { libc::poll(pending.as_mut_ptr(), 1, 250) };
            let now = terminal_size();
            if ready <= 0 {
                if now != size {
                    size = now;
                    self.draw(size);
                }
                continue;
            }
            let mut input = Vec::new();
            if !read_more(&mut input) {
                return;
            }
            // a key whose bytes came in two reads (an arrow over a slow link, ü): the
            // rest is there in a moment, and an Esc with nothing after it is the key
            while unfinished(&input) {
                let mut more = [libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 }];
                // SAFETY: poll on one descriptor this array holds
                if unsafe { libc::poll(more.as_mut_ptr(), 1, 30) } <= 0 || !read_more(&mut input) {
                    break;
                }
            }
            let keys = parse_keys(&input);
            for key in keys {
                if !self.key(key) {
                    return;
                }
            }
            size = now;
            self.draw(size);
        }
    }

    fn item(&self) -> &Item {
        match &self.rows[self.at] {
            Row::Setting(item) => item,
            Row::Heading(_) => unreachable!("the cursor is always on a setting"),
        }
    }

    /// What the settings are now, the file's and the defaults.
    fn config(&self) -> Config {
        toml::from_str(&self.doc.to_string()).unwrap_or_default()
    }

    /// Whether the file itself sets this one (not left to the default).
    fn is_set(&self, item: &Item) -> bool {
        match item.table {
            Some(table) => self.doc.get(table).and_then(|t| t.get(item.key)).is_some(),
            None => self.doc.get(item.key).is_some(),
        }
    }

    /// Handles one key; false to leave.
    fn key(&mut self, key: Key) -> bool {
        if let Some(typing) = &mut self.typing {
            match key {
                Key::Char(c) => typing.text.push(c),
                Key::Space => typing.text.push(' '),
                Key::Backspace => {
                    typing.text.pop();
                },
                Key::ClearLine => typing.text.clear(),
                Key::Enter => {
                    let text = typing.text.trim().to_string();
                    self.typing = None;
                    self.typed(text);
                },
                Key::Escape | Key::Quit => self.typing = None,
                _ => {},
            }
            return true;
        }
        match key {
            Key::Quit | Key::Escape | Key::Char('q') => return false,
            Key::Up | Key::Char('k') => self.step_cursor(-1),
            Key::Down | Key::Char('j') => self.step_cursor(1),
            Key::Left | Key::Char('h') => self.change(-1),
            Key::Right | Key::Char('l') => self.change(1),
            Key::Enter | Key::Space => self.enter(),
            Key::Char('r') => self.reset(),
            _ => {},
        }
        true
    }

    fn step_cursor(&mut self, by: isize) {
        let mut at = self.at as isize;
        loop {
            at += by;
            if at < 0 || at >= self.rows.len() as isize {
                return;
            }
            if matches!(self.rows[at as usize], Row::Setting(_)) {
                self.at = at as usize;
                return;
            }
        }
    }

    /// ← and →: the next value one way or the other.
    fn change(&mut self, by: isize) {
        let item = self.item();
        let now = (item.get)(&self.config());
        let next = match (item.kind, now) {
            (Kind::Bool, Value::Bool(on)) => toml_edit::value(!on),
            (Kind::Choice(words), Value::Text(word)) => toml_edit::value(cycle(words, &word, by)),
            (Kind::Number { step, min, max, decimals }, Value::Number(n)) => {
                number(((n / step).round() + by as f64) * step, min, max, decimals)
            },
            (Kind::Folder, Value::Text(written)) => {
                let mut words = vec!["current", "home", "/"];
                if !words.contains(&written.as_str()) {
                    words.push(&written);
                }
                toml_edit::value(cycle(&words, &written, by))
            },
            // a font's name has no next: Enter types one
            _ => return,
        };
        self.set(next);
    }

    /// Enter: a switch is flipped, a choice goes on, and text or a folder is typed.
    fn enter(&mut self) {
        let item = self.item();
        let now = (item.get)(&self.config());
        match (item.kind, now) {
            (Kind::Bool | Kind::Choice(_), _) => self.change(1),
            (Kind::Number { decimals, .. }, Value::Number(n)) => {
                self.typing = Some(Typing { text: format!("{n:.decimals$}") })
            },
            (Kind::Folder, Value::Text(written)) => {
                let text = if matches!(written.as_str(), "current" | "home") { String::new() } else { written };
                self.typing = Some(Typing { text });
            },
            (Kind::Picture, Value::Text(written)) => {
                let text = if written == "none" { String::new() } else { written };
                self.typing = Some(Typing { text });
            },
            (Kind::Text, Value::Text(text)) => self.typing = Some(Typing { text }),
            _ => {},
        }
    }

    /// What was typed for the setting under the cursor.
    fn typed(&mut self, text: String) {
        let item = self.item();
        let value = match item.kind {
            Kind::Number { min, max, decimals, .. } => match text.parse::<f64>() {
                Ok(n) if n.is_finite() => number(n, min, max, decimals),
                _ => return self.say(format!("{text:?} isn't a number"), false),
            },
            Kind::Folder => {
                if text.is_empty() {
                    return;
                }
                match TabFolder::parse(&text) {
                    Err(why) => return self.say(why, false),
                    // the two words have no folder to look for
                    Ok(TabFolder::Current | TabFolder::Home) => {},
                    Ok(folder) if folder.folder().is_none() => {
                        return self.say(format!("there is no folder {text}"), false);
                    },
                    Ok(_) => {},
                }
                toml_edit::value(text)
            },
            Kind::Picture => {
                if text.is_empty() {
                    return;
                }
                // the menu's own folder is no one else's: a picture is given from / or ~
                let Some(path) = expand_home(&text).filter(|path| path.is_absolute()) else {
                    return self.say(format!("{text} isn't a whole path: start it with / or ~/"), false);
                };
                if !path.is_file() {
                    return self.say(format!("there is no file {text}"), false);
                }
                let kind = path.extension().and_then(|kind| kind.to_str()).map(str::to_ascii_lowercase);
                const EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "bmp"];
                if !kind.is_some_and(|kind| EXTS.contains(&kind.as_str())) {
                    return self
                        .say(format!("{text} isn't a picture lumen can show (PNG, JPEG, WebP, GIF, BMP)"), false);
                }
                toml_edit::value(text)
            },
            Kind::Text if text.is_empty() => return,
            _ => toml_edit::value(text),
        };
        self.set(value);
    }

    /// `r`: the setting goes back to its default, by leaving it out of the file.
    fn reset(&mut self) {
        let (table, key) = (self.item().table, self.item().key);
        if !self.is_set(self.item()) {
            return self.say("that is the default already".into(), true);
        }
        self.write(|doc| {
            match table {
                Some(table) => {
                    if let Some(t) = doc.get_mut(table).and_then(|t| t.as_table_like_mut()) {
                        t.remove(key);
                    }
                },
                None => {
                    doc.remove(key);
                },
            };
        });
    }

    fn set(&mut self, value: toml_edit::Item) {
        let (table, key) = (self.item().table, self.item().key);
        self.write(|doc| match table {
            Some(table) => {
                let t = doc.entry(table).or_insert(toml_edit::table());
                if let Some(t) = t.as_table_like_mut() {
                    t.insert(key, value);
                }
            },
            None => {
                doc.insert(key, value);
            },
        });
    }

    /// Makes a change to the file and writes it, if what comes out is a config lumen
    /// takes. A file changed by hand since it was read is read again first.
    fn write(&mut self, change: impl FnOnce(&mut DocumentMut)) {
        let on_disk = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            // removed meanwhile: the change goes into a file of its own
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return self.say(format!("can't read {} again: {e}", self.path.display()), false),
        };
        if on_disk != self.text {
            match on_disk.parse::<DocumentMut>() {
                Ok(doc) => (self.doc, self.text) = (doc, on_disk),
                Err(e) => return self.say(format!("the file was changed and isn't valid TOML now: {e}"), false),
            }
        }
        let mut doc = self.doc.clone();
        change(&mut doc);
        let text = doc.to_string();
        if let Err(e) = toml::from_str::<Config>(&text) {
            return self.say(format!("lumen wouldn't take that: {}", e.message()), false);
        }
        match write_file(&self.path, &text) {
            Ok(()) => {
                (self.doc, self.text) = (doc, text);
                let item = self.item();
                let value = shown(item.kind, (item.get)(&self.config()));
                self.say(format!("{} is {value} now", item.label), true);
            },
            Err(e) => self.say(format!("can't write {}: {e}", self.path.display()), false),
        }
    }

    fn say(&mut self, text: String, good: bool) {
        self.said = Some((text, good));
    }

    fn draw(&mut self, (columns, lines): (usize, usize)) {
        let (r, g, b) = self.accent;
        let accent = format!("\x1b[38;2;{r};{g};{b}m");
        let config = self.config();
        let mut out = String::from("\x1b[H");
        let line = |out: &mut String, text: &str| {
            out.push_str(text);
            out.push_str("\x1b[0m\x1b[K\r\n");
        };
        line(&mut out, "");
        line(&mut out, &format!("  {accent}\x1b[1m✦ lumen settings\x1b[0m"));
        let home = dirs::home_dir().unwrap_or_default();
        let shown_path = match self.path.strip_prefix(&home) {
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => self.path.display().to_string(),
        };
        line(
            &mut out,
            &format!(
                "  \x1b[2m{} · each change is saved and shows at once",
                // the two spaces before it and the 41 characters after it fit on the line too
                clip(&shown_path, columns.saturating_sub(44))
            ),
        );
        line(&mut out, "");
        // the list, as much of it as fits, with the cursor's row in view
        let room = lines.saturating_sub(10).max(3);
        if self.at < self.top + 1 {
            self.top = self.at.saturating_sub(1);
        }
        if self.at >= self.top + room {
            self.top = self.at + 1 - room;
        }
        let label_width = 30;
        for (index, row) in self.rows.iter().enumerate().skip(self.top).take(room) {
            match row {
                Row::Heading(name) => line(&mut out, &format!("  \x1b[1m{name}")),
                Row::Setting(item) => {
                    let value = shown(item.kind, (item.get)(&config));
                    let value = if self.is_set(item) { value } else { format!("\x1b[2m{value}") };
                    let label = format!("{:<label_width$}", item.label);
                    if index == self.at {
                        line(&mut out, &format!("  {accent}\x1b[1m› {label}\x1b[0m {accent}{value}"));
                    } else {
                        line(&mut out, &format!("    {label} {value}"));
                    }
                },
            }
        }
        for _ in self.rows.len().saturating_sub(self.top).min(room)..room {
            line(&mut out, "");
        }
        line(&mut out, "");
        let item = self.item();
        line(&mut out, &format!("  \x1b[2m{}", clip(item.help, columns.saturating_sub(4))));
        match &self.typing {
            Some(typing) => {
                line(&mut out, &format!("  {accent}{}: \x1b[0m{}\x1b[7m \x1b[0m", item.label, typing.text));
                line(&mut out, "  \x1b[2menter  keep it    esc  leave it as it was");
            },
            None => {
                match &self.said {
                    Some((text, true)) => {
                        line(&mut out, &format!("  {accent}{}", clip(text, columns.saturating_sub(4))))
                    },
                    Some((text, false)) => {
                        line(&mut out, &format!("  \x1b[31m{}", clip(text, columns.saturating_sub(4))))
                    },
                    None => line(&mut out, ""),
                }
                line(&mut out, "  \x1b[2m↑↓ move   ←→ change   enter switch or type   r default   q leave");
            },
        }
        out.push_str("\x1b[J");
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
}

/// The next of `words` after `now` (or before it, for a negative `by`), around the end.
fn cycle<'a>(words: &[&'a str], now: &str, by: isize) -> &'a str {
    let at = words.iter().position(|word| *word == now).unwrap_or(0) as isize;
    words[(at + by).rem_euclid(words.len() as isize) as usize]
}

/// A number for the file: kept between the ends, rounded to its decimals, and a whole
/// one for a setting without decimals (scrollback, a font's weight), which lumen reads
/// as a count and not as `400.0`.
fn number(n: f64, min: f64, max: f64, decimals: usize) -> toml_edit::Item {
    let n = n.clamp(min, max);
    let scale = 10f64.powi(decimals as i32);
    let n = (n * scale).round() / scale;
    if decimals == 0 { toml_edit::value(n as i64) } else { toml_edit::value(n) }
}

/// A value as the menu shows it: a number to its setting's decimals (the config keeps
/// it as an f32, whose 0.95 is 0.949999988… as an f64), without zeros at the end.
fn shown(kind: Kind, value: Value) -> String {
    match value {
        Value::Bool(true) => "on".into(),
        Value::Bool(false) => "off".into(),
        Value::Number(n) => {
            let decimals = if let Kind::Number { decimals, .. } = kind { decimals } else { 2 };
            let text = format!("{n:.decimals$}");
            if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_string() } else { text }
        },
        Value::Text(text) => text,
    }
}

fn clip(text: &str, most: usize) -> String {
    let most = most.max(10);
    if text.chars().count() <= most {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(most - 1).collect();
    clipped.push('…');
    clipped
}

/// The file `path` names, through links, also one that a link names but that isn't made
/// yet: writing there keeps the link.
fn followed(path: PathBuf) -> PathBuf {
    let mut path = path;
    // as many links as the system follows itself
    for _ in 0..40 {
        let Ok(target) = std::fs::read_link(&path) else { break };
        path = match path.parent() {
            Some(dir) if target.is_relative() => dir.join(target),
            _ => target,
        };
    }
    path
}

/// Writes the file through one beside it that takes its place at once, so that a
/// running lumen never reads half of it, with the mode the file had. The file beside it
/// has a name of its own, made anew: never one that was there.
fn write_file(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let next = path.with_file_name(format!(".lumen.toml.settings-{}-{stamp}", std::process::id()));
    // only a file this made is cleared away after a failure: never one that was there
    let mut made = false;
    let put = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&next)?;
        made = true;
        file.write_all(text.as_bytes())?;
        if let Ok(meta) = std::fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        }
        file.sync_all()?;
        std::fs::rename(&next, path)
    })();
    if put.is_err() && made {
        let _ = std::fs::remove_file(&next);
    }
    put
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Key {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Space,
    Backspace,
    ClearLine,
    Escape,
    Quit,
    Char(char),
}

/// The keys in what the terminal sent: arrows in both of their forms, and text.
fn parse_keys(bytes: &[u8]) -> Vec<Key> {
    let mut keys = Vec::new();
    let text = String::from_utf8_lossy(bytes);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let key = match c {
            '\x1b' => match (chars.peek().copied(), chars.clone().nth(1)) {
                (Some('[' | 'O'), Some(code @ ('A' | 'B' | 'C' | 'D'))) => {
                    chars.next();
                    chars.next();
                    match code {
                        'A' => Key::Up,
                        'B' => Key::Down,
                        'C' => Key::Right,
                        _ => Key::Left,
                    }
                },
                (Some('[' | 'O'), Some(_)) => {
                    // a sequence the menu has no use for: skipped to its end
                    chars.next();
                    while chars.next_if(|c| !c.is_ascii_alphabetic() && *c != '~').is_some() {}
                    chars.next();
                    continue;
                },
                _ => Key::Escape,
            },
            '\r' | '\n' => Key::Enter,
            ' ' => Key::Space,
            '\x7f' | '\x08' => Key::Backspace,
            '\x15' => Key::ClearLine,
            '\x03' | '\x04' => Key::Quit,
            c if !c.is_control() => Key::Char(c),
            _ => continue,
        };
        keys.push(key);
    }
    keys
}

/// Reads what the terminal has sent onto `input`; false when it is gone.
fn read_more(input: &mut Vec<u8>) -> bool {
    let mut buf = [0u8; 4096];
    // SAFETY: read into a buffer of its own length
    let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
    if n <= 0 {
        return false;
    }
    input.extend_from_slice(&buf[..n as usize]);
    true
}

/// Whether `input` ends in the middle of a key: an Esc that may begin a sequence, a
/// sequence without its last byte, or a character cut between its bytes.
fn unfinished(input: &[u8]) -> bool {
    if std::str::from_utf8(input).is_err_and(|e| e.error_len().is_none()) {
        return true;
    }
    let Some(at) = input.iter().rposition(|&b| b == 0x1b) else { return false };
    match &input[at + 1..] {
        [] | [b'[' | b'O'] => true,
        [b'[', rest @ ..] => !rest.iter().any(|b| b.is_ascii_alphabetic() || *b == b'~'),
        _ => false,
    }
}

fn terminal_size() -> (usize, usize) {
    // SAFETY: TIOCGWINSZ fills the winsize it is given
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(std::io::stdout().as_raw_fd(), libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0 {
        (size.ws_col.into(), size.ws_row.into())
    } else {
        (80, 24)
    }
}

/// The terminal as it was before the menu took it, for a signal that ends the menu
/// before [`Raw`] is dropped.
static SAVED: std::sync::OnceLock<libc::termios> = std::sync::OnceLock::new();

/// Gives the terminal back, then ends as the signal would have: `kill` (SIGTERM), a
/// closed terminal (SIGHUP), or the other ends of a process.
extern "C" fn give_back(signal: libc::c_int) {
    const BACK: &[u8] = b"\x1b[?25h\x1b[?1049l";
    // SAFETY: write, tcsetattr and _exit are async-signal-safe; SAVED is set before this
    // handler is installed and never changes
    unsafe {
        libc::write(1, BACK.as_ptr().cast(), BACK.len());
        if let Some(saved) = SAVED.get() {
            libc::tcsetattr(0, libc::TCSANOW, saved);
        }
        libc::_exit(128 + signal);
    }
}

/// The terminal in raw mode, on its other screen, without a cursor, until dropped.
struct Raw {
    saved: libc::termios,
}

impl Raw {
    fn enter() -> std::io::Result<Raw> {
        // SAFETY: tcgetattr on stdin into a termios this function owns
        let saved = unsafe {
            let mut saved: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut saved) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            saved
        };
        // the way back is in place before the terminal is taken: a signal at any moment
        // after this gives it back
        let _ = SAVED.set(saved);
        for signal in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
            // SAFETY: a handler that only does what is safe in one
            unsafe { libc::signal(signal, give_back as *const () as libc::sighandler_t) };
        }
        let mut raw = saved;
        // SAFETY: cfmakeraw and tcsetattr on a termios this function owns. TCSAFLUSH drops
        // what was typed before the menu was there: a second Enter after /settings lands
        // in this tab before the menu starts, and isn't meant for it.
        unsafe {
            libc::cfmakeraw(&mut raw);
            if libc::tcsetattr(0, libc::TCSAFLUSH, &raw) != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        print!("\x1b[?1049h\x1b[?25l");
        let _ = std::io::stdout().flush();
        Ok(Raw { saved })
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        print!("\x1b[?25h\x1b[?1049l");
        let _ = std::io::stdout().flush();
        // SAFETY: the termios saved when the terminal was taken
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.saved) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A menu on a file of its own, as `lumen settings` opens it.
    fn menu_on(text: &str) -> (Menu, PathBuf) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("lumen-settings-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lumen.toml");
        std::fs::write(&path, text).unwrap();
        let rows = rows();
        let at = rows.iter().position(|row| matches!(row, Row::Setting(_))).unwrap();
        let menu = Menu {
            rows,
            path: path.clone(),
            text: text.into(),
            doc: text.parse().unwrap(),
            at,
            top: 0,
            typing: None,
            said: None,
            accent: (255, 200, 120),
        };
        (menu, dir)
    }

    fn go_to(menu: &mut Menu, table: Option<&str>, key: &str) {
        menu.at = menu
            .rows
            .iter()
            .position(|row| matches!(row, Row::Setting(item) if item.table == table && item.key == key))
            .unwrap();
    }

    #[test]
    fn every_setting_reads_what_the_defaults_say() {
        let config = Config::default();
        for row in rows() {
            if let Row::Setting(item) = row {
                // each getter runs, and the defaults parse back
                let _ = (item.get)(&config);
            }
        }
        assert_eq!(toml::from_str::<Config>("").unwrap().new_tab_folder, TabFolder::Current);
    }

    #[test]
    fn a_change_is_written_and_keeps_the_rest_of_the_file() {
        let text = "# my own words\nscrollback = 5000 # mine\n\n[font]\nfamily = \"Lilex\"\n";
        let (mut menu, dir) = menu_on(text);
        go_to(&mut menu, Some("font"), "size");
        menu.key(Key::Right);
        go_to(&mut menu, Some("cursor"), "blink");
        menu.key(Key::Enter);
        go_to(&mut menu, None, "new_tab_folder");
        menu.key(Key::Right);
        let written = std::fs::read_to_string(dir.join("lumen.toml")).unwrap();
        assert!(written.starts_with("# my own words\nscrollback = 5000 # mine\n"), "{written}");
        let config: Config = toml::from_str(&written).unwrap();
        assert_eq!(config.font.family, "Lilex");
        assert_eq!(config.font.size, 12.5);
        assert!(!config.cursor.blink);
        assert_eq!(config.new_tab_folder, TabFolder::Home);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_folder_is_typed_and_checked_and_reset_goes_back_to_the_default() {
        let (mut menu, dir) = menu_on("");
        go_to(&mut menu, None, "new_tab_folder");
        menu.key(Key::Enter);
        for c in "/no/such/folder/here".chars() {
            menu.key(Key::Char(c));
        }
        menu.key(Key::Enter);
        assert!(matches!(&menu.said, Some((text, false)) if text.contains("no folder")));
        menu.key(Key::Enter);
        for c in "/".chars() {
            menu.key(Key::Char(c));
        }
        menu.key(Key::Enter);
        let config: Config = toml::from_str(&std::fs::read_to_string(dir.join("lumen.toml")).unwrap()).unwrap();
        assert_eq!(config.new_tab_folder, TabFolder::Folder("/".into()));
        // the words the help line names can be typed too (over the folder it starts with)
        menu.key(Key::Enter);
        menu.key(Key::ClearLine);
        for c in "home".chars() {
            menu.key(Key::Char(c));
        }
        menu.key(Key::Enter);
        assert_eq!(menu.config().new_tab_folder, TabFolder::Home);
        menu.key(Key::Char('r'));
        assert!(!std::fs::read_to_string(dir.join("lumen.toml")).unwrap().contains("new_tab_folder"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_changed_by_hand_meanwhile_is_not_written_over() {
        let (mut menu, dir) = menu_on("scrollback = 1000\n");
        std::fs::write(dir.join("lumen.toml"), "scrollback = 2000\ncopy_on_select = true\n").unwrap();
        go_to(&mut menu, Some("cursor"), "glow");
        menu.key(Key::Enter);
        let config: Config = toml::from_str(&std::fs::read_to_string(dir.join("lumen.toml")).unwrap()).unwrap();
        assert_eq!(config.scrollback, 2000);
        assert!(config.copy_on_select);
        assert!(!config.cursor.glow);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_link_to_a_file_not_made_yet_stays_a_link() {
        let (mut menu, dir) = menu_on("");
        let real = dir.join("dotfiles/lumen.toml");
        let link = dir.join("link.toml");
        std::os::unix::fs::symlink("dotfiles/lumen.toml", &link).unwrap();
        menu.path = followed(link.clone());
        assert_eq!(menu.path, real);
        go_to(&mut menu, Some("cursor"), "glow");
        menu.key(Key::Enter);
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert!(std::fs::read_to_string(&real).unwrap().contains("glow = false"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_file_beside_the_config_is_never_touched_and_a_removed_file_starts_anew() {
        let (mut menu, dir) = menu_on("scrollback = 1000\n");
        std::fs::write(dir.join(".lumen.toml.settings"), "mine").unwrap();
        std::fs::remove_file(dir.join("lumen.toml")).unwrap();
        go_to(&mut menu, Some("cursor"), "glow");
        menu.key(Key::Enter);
        let written = std::fs::read_to_string(dir.join("lumen.toml")).unwrap();
        assert!(!written.contains("scrollback"), "the removed file's settings came back: {written}");
        assert_eq!(std::fs::read_to_string(dir.join(".lumen.toml.settings")).unwrap(), "mine");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "nothing else is left beside it");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_setting_can_be_changed_both_ways() {
        let (mut menu, dir) = menu_on("");
        let settings: Vec<(Option<&str>, &str)> = menu
            .rows
            .iter()
            .filter_map(|row| match row {
                // a name or a file is typed: it has no next one
                Row::Setting(item) if !matches!(item.kind, Kind::Text | Kind::Picture) => Some((item.table, item.key)),
                _ => None,
            })
            .collect();
        for (table, key) in settings {
            for way in [Key::Right, Key::Left, Key::Left] {
                go_to(&mut menu, table, key);
                menu.said = None;
                menu.key(way);
                assert!(matches!(&menu.said, Some((_, true))), "{table:?}.{key}: {:?}", menu.said);
            }
        }
        // what was written is a file lumen takes, whole numbers as whole numbers
        let written = std::fs::read_to_string(dir.join("lumen.toml")).unwrap();
        let config: Config = toml::from_str(&written).unwrap();
        assert_eq!(config.font.weight, 300, "{written}");
        assert!(written.contains("weight = 300\n"), "{written}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_picture_is_typed_and_checked() {
        let (mut menu, dir) = menu_on("");
        go_to(&mut menu, Some("window"), "background_image");
        menu.key(Key::Enter);
        for c in "/no/such/picture.png".chars() {
            menu.key(Key::Char(c));
        }
        menu.key(Key::Enter);
        assert!(matches!(&menu.said, Some((text, false)) if text.contains("no file")));
        let type_in = |menu: &mut Menu, text: &str| {
            menu.key(Key::Enter);
            for c in text.chars() {
                menu.key(Key::Char(c));
            }
            menu.key(Key::Enter);
        };
        // a path from the menu's own folder would mean another folder to lumen
        type_in(&mut menu, "wall.png");
        assert!(matches!(&menu.said, Some((text, false)) if text.contains("whole path")));
        let notes = dir.join("notes.txt");
        std::fs::write(&notes, b"no picture").unwrap();
        type_in(&mut menu, &notes.to_string_lossy());
        assert!(matches!(&menu.said, Some((text, false)) if text.contains("isn't a picture")));
        assert_eq!(menu.config().window.background_image, None);
        let picture = dir.join("wall.PNG");
        std::fs::write(&picture, b"not checked for being a picture").unwrap();
        menu.key(Key::Enter);
        for c in picture.to_string_lossy().chars() {
            menu.key(Key::Char(c));
        }
        menu.key(Key::Enter);
        assert_eq!(menu.config().window.background_image(), Some(picture));
        menu.key(Key::Char('r'));
        assert_eq!(menu.config().window.background_image, None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn padding_written_apart_is_shown_and_changed_as_one_number() {
        let (mut menu, dir) = menu_on("[window]\npadding = { x = 4, y = 0 }\n");
        go_to(&mut menu, Some("window"), "padding");
        menu.key(Key::Right);
        assert_eq!(menu.config().window.padding, crate::config::Padding { x: 5., y: 5. });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn numbers_stay_between_their_ends() {
        let (mut menu, dir) = menu_on("[window]\nopacity = 0.95\n");
        go_to(&mut menu, Some("window"), "opacity");
        menu.key(Key::Right);
        menu.key(Key::Right);
        assert_eq!(menu.config().window.opacity, 1.0);
        menu.key(Key::Enter);
        for _ in 0..4 {
            menu.key(Key::Backspace);
        }
        for c in "7".chars() {
            menu.key(Key::Char(c));
        }
        menu.key(Key::Enter);
        assert_eq!(menu.config().window.opacity, 1.0, "7 is kept at the end, 1");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn numbers_are_shown_to_their_decimals() {
        let opacity = Kind::Number { step: 0.05, min: 0., max: 1., decimals: 2 };
        assert_eq!(shown(opacity, Value::Number(0.95f32.into())), "0.95");
        assert_eq!(shown(opacity, Value::Number(1.0)), "1");
        assert_eq!(shown(opacity, Value::Number(1.2f32.into())), "1.2");
        let size = Kind::Number { step: 0.5, min: 4., max: 96., decimals: 1 };
        assert_eq!(shown(size, Value::Number(12.5)), "12.5");
        let lines = Kind::Number { step: 1000., min: 0., max: 1e6, decimals: 0 };
        assert_eq!(shown(lines, Value::Number(10000.)), "10000");
    }

    #[test]
    fn keys_are_read_in_both_forms() {
        assert_eq!(parse_keys(b"\x1b[A\x1bOB\x1b[C\x1b[D"), [Key::Up, Key::Down, Key::Right, Key::Left]);
        assert_eq!(parse_keys(b"\x1b"), [Key::Escape]);
        // a key cut between two reads waits for its rest; a whole one doesn't
        for cut in [&b"\x1b"[..], b"\x1b[", b"\x1bO", b"\x1b[5", "ü".as_bytes().split_at(1).0] {
            assert!(unfinished(cut), "{cut:?}");
        }
        for whole in [&b"\x1b[A"[..], b"\x1b[5~", b"j", "ü".as_bytes(), b"\x1bx"] {
            assert!(!unfinished(whole), "{whole:?}");
        }
        assert_eq!(parse_keys(b"\x1b[5~j"), [Key::Char('j')]);
        assert_eq!(parse_keys("ü \r".as_bytes()), [Key::Char('ü'), Key::Space, Key::Enter]);
    }
}
