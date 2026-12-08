//! Everything a key can be bound to, and the keys that are: lumen's own, and
//! what `[keys]` in the config makes of them.

use crate::config::{Binding, Config};
use crate::ui_types::{Keystroke, Modifiers};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Copy,
    Paste,
    ScrollPageUp,
    ScrollPageDown,
    ScrollLineUp,
    ScrollLineDown,
    ScrollTop,
    ScrollBottom,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ToggleSearch,
    PreviousCommand,
    NextCommand,
    CopyOutput,
    NewTab,
    CloseTab,
    NextTab,
    PreviousTab,
    MoveTabLeft,
    MoveTabRight,
    SplitRight,
    SplitDown,
    ClosePane,
    FocusLeft,
    FocusRight,
    FocusUp,
    FocusDown,
    ToggleZoomPane,
    NewWindow,
    OpenPulse,
    OpenPrism,
    Quit,
    /// Go to a tab by its place: 1 is the first, 9 the last.
    GoToTab(usize),
    /// Text for the program in the pane, as if typed (`{ send = "..." }`).
    SendText(String),
}

/// Where a key bound to an action works.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// Anywhere in a window.
    Window,
    /// In a terminal pane.
    Pane,
    /// In a pane whose shell marks its commands, outside a full-screen program.
    Shell,
}

impl Scope {
    #[inline]
    fn matches(self, ctx: KeyContext) -> bool {
        match self {
            Scope::Window => true,
            Scope::Pane => ctx.terminal,
            Scope::Shell => ctx.terminal && ctx.marks && !ctx.alt_screen,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct KeyContext {
    pub terminal: bool,
    pub marks: bool,
    pub alt_screen: bool,
}

/// Result of feeding one keystroke into [`KeyMap`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MatchResult {
    /// Matched a complete binding.
    Matched(Action),
    /// Matches a prefix of a multi-key chord (`ctrl-k ctrl-c`); wait for the next key.
    Pending,
    /// No binding matches.
    None,
}

struct Entry {
    strokes: Vec<(Modifiers, String)>,
    action: Action,
    scope: Scope,
}

/// Compiled keybinding table built from defaults + user `[keys]` overrides.
#[derive(Default)]
pub struct KeyMap {
    entries: Vec<Entry>,
    pending: Vec<(Modifiers, String)>,
}

impl KeyMap {
    pub fn from_config(config: &Config) -> Self {
        let user = &config.keys.0;
        let user_keys: Vec<Vec<(Modifiers, String)>> = user.iter().filter_map(|(keys, _)| parse(keys).ok()).collect();
        let mut entries = Vec::with_capacity(DEFAULTS.len() + user.len());
        for &(keys, name) in DEFAULTS {
            let Ok(strokes) = parse(keys) else { continue };
            if user_keys.iter().any(|u| overlap(u, &strokes)) {
                continue;
            }
            if let Some((action, scope)) = lookup_named(name) {
                entries.push(Entry { strokes, action, scope });
            }
        }
        for (keys, binding) in user {
            let Ok(strokes) = parse(keys) else { continue };
            match binding {
                Binding::Action(name) => {
                    if let Some((action, scope)) = lookup_named(name) {
                        entries.push(Entry { strokes, action, scope });
                    }
                },
                Binding::Send(text) => {
                    entries.push(Entry { strokes, action: Action::SendText(text.clone()), scope: Scope::Pane });
                },
                Binding::Unbound => {},
            }
        }
        Self { entries, pending: Vec::new() }
    }

    #[allow(dead_code)]
    pub fn clear_pending(&mut self) {
        self.pending.clear();
    }

    pub fn resolve(&mut self, stroke: &Keystroke, ctx: KeyContext) -> MatchResult {
        let mut seq = self.pending.clone();
        seq.push((stroke.modifiers, stroke.key.clone()));

        // Check longer sequence first; fall back to just this key if a chord aborted.
        let mut exact: Option<Action> = None;
        let mut has_prefix = false;
        for entry in &self.entries {
            if !entry.scope.matches(ctx) {
                continue;
            }
            if entry.strokes == seq {
                exact = Some(entry.action.clone());
            } else if entry.strokes.len() > seq.len() && entry.strokes[..seq.len()] == seq[..] {
                has_prefix = true;
            }
        }
        if has_prefix {
            self.pending = seq;
            return MatchResult::Pending;
        }
        if let Some(action) = exact {
            self.pending.clear();
            return MatchResult::Matched(action);
        }
        if !self.pending.is_empty() {
            self.pending.clear();
            return self.resolve(stroke, ctx);
        }
        MatchResult::None
    }
}

fn lookup_named(name: &str) -> Option<(Action, Scope)> {
    NAMED.iter().find(|(known, ..)| *known == name).map(|&(_, make, scope)| (make(), scope))
}

type Make = fn() -> Action;

/// The actions, by the names `[keys]` knows them by.
static NAMED: &[(&str, Make, Scope)] = &[
    ("copy", || Action::Copy, Scope::Pane),
    ("paste", || Action::Paste, Scope::Pane),
    ("scroll_page_up", || Action::ScrollPageUp, Scope::Pane),
    ("scroll_page_down", || Action::ScrollPageDown, Scope::Pane),
    ("scroll_line_up", || Action::ScrollLineUp, Scope::Pane),
    ("scroll_line_down", || Action::ScrollLineDown, Scope::Pane),
    ("scroll_top", || Action::ScrollTop, Scope::Pane),
    ("scroll_bottom", || Action::ScrollBottom, Scope::Pane),
    ("zoom_in", || Action::ZoomIn, Scope::Pane),
    ("zoom_out", || Action::ZoomOut, Scope::Pane),
    ("zoom_reset", || Action::ZoomReset, Scope::Pane),
    ("search", || Action::ToggleSearch, Scope::Pane),
    ("previous_command", || Action::PreviousCommand, Scope::Shell),
    ("next_command", || Action::NextCommand, Scope::Shell),
    ("copy_output", || Action::CopyOutput, Scope::Shell),
    ("new_tab", || Action::NewTab, Scope::Window),
    ("close_tab", || Action::CloseTab, Scope::Window),
    ("next_tab", || Action::NextTab, Scope::Window),
    ("previous_tab", || Action::PreviousTab, Scope::Window),
    ("move_tab_left", || Action::MoveTabLeft, Scope::Window),
    ("move_tab_right", || Action::MoveTabRight, Scope::Window),
    ("tab_1", || Action::GoToTab(1), Scope::Window),
    ("tab_2", || Action::GoToTab(2), Scope::Window),
    ("tab_3", || Action::GoToTab(3), Scope::Window),
    ("tab_4", || Action::GoToTab(4), Scope::Window),
    ("tab_5", || Action::GoToTab(5), Scope::Window),
    ("tab_6", || Action::GoToTab(6), Scope::Window),
    ("tab_7", || Action::GoToTab(7), Scope::Window),
    ("tab_8", || Action::GoToTab(8), Scope::Window),
    ("last_tab", || Action::GoToTab(9), Scope::Window),
    ("split_right", || Action::SplitRight, Scope::Window),
    ("split_down", || Action::SplitDown, Scope::Window),
    ("close_pane", || Action::ClosePane, Scope::Window),
    ("focus_left", || Action::FocusLeft, Scope::Window),
    ("focus_right", || Action::FocusRight, Scope::Window),
    ("focus_up", || Action::FocusUp, Scope::Window),
    ("focus_down", || Action::FocusDown, Scope::Window),
    ("zoom_pane", || Action::ToggleZoomPane, Scope::Window),
    ("new_window", || Action::NewWindow, Scope::Window),
    ("open_pulse", || Action::OpenPulse, Scope::Window),
    ("open_prism", || Action::OpenPrism, Scope::Window),
    ("quit", || Action::Quit, Scope::Window),
];

/// lumen's own keys, and the actions they are bound to.
const DEFAULTS: &[(&str, &str)] = &[
    ("ctrl-shift-c", "copy"),
    ("ctrl-shift-v", "paste"),
    ("shift-insert", "paste"),
    ("shift-pageup", "scroll_page_up"),
    ("shift-pagedown", "scroll_page_down"),
    ("shift-home", "scroll_top"),
    ("shift-end", "scroll_bottom"),
    ("ctrl-=", "zoom_in"),
    ("ctrl-+", "zoom_in"),
    ("ctrl--", "zoom_out"),
    ("ctrl-0", "zoom_reset"),
    ("ctrl-shift-f", "search"),
    ("ctrl-shift-up", "previous_command"),
    ("ctrl-shift-down", "next_command"),
    ("ctrl-shift-o", "copy_output"),
    ("ctrl-shift-t", "new_tab"),
    ("ctrl-shift-w", "close_pane"),
    ("ctrl-shift-q", "close_tab"),
    ("ctrl-tab", "next_tab"),
    ("ctrl-shift-tab", "previous_tab"),
    ("ctrl-pagedown", "next_tab"),
    ("ctrl-pageup", "previous_tab"),
    ("ctrl-shift-pageup", "move_tab_left"),
    ("ctrl-shift-pagedown", "move_tab_right"),
    ("ctrl-shift-d", "split_right"),
    ("ctrl-shift-e", "split_down"),
    ("ctrl-alt-left", "focus_left"),
    ("ctrl-alt-right", "focus_right"),
    ("ctrl-alt-up", "focus_up"),
    ("ctrl-alt-down", "focus_down"),
    ("ctrl-shift-enter", "zoom_pane"),
    ("ctrl-shift-n", "new_window"),
    ("alt-1", "tab_1"),
    ("alt-2", "tab_2"),
    ("alt-3", "tab_3"),
    ("alt-4", "tab_4"),
    ("alt-5", "tab_5"),
    ("alt-6", "tab_6"),
    ("alt-7", "tab_7"),
    ("alt-8", "tab_8"),
    ("alt-9", "last_tab"),
];

const KEY_NAMES: &[&str] = &[
    "enter",
    "tab",
    "space",
    "backspace",
    "delete",
    "escape",
    "insert",
    "home",
    "end",
    "pageup",
    "pagedown",
    "up",
    "down",
    "left",
    "right",
    "menu",
    "print",
    "pause",
    "back",
    "forward",
];

/// The action of this name, as the config can keep it.
pub fn named(name: &str) -> Option<&'static str> {
    NAMED.iter().find(|(known, ..)| *known == name).map(|(known, ..)| *known)
}

/// The keystrokes a binding is pressed with: one, or several one after
/// another (`ctrl-k ctrl-c`). Two ways of writing the same keys give the same.
pub fn parse(keys: &str) -> Result<Vec<(Modifiers, String)>, String> {
    let mut strokes = Vec::new();
    for part in keys.split_whitespace() {
        let stroke = Keystroke::parse(part)
            .map_err(|_| format!("keys: {keys:?} is not a key (write them as \"ctrl-shift-t\")"))?;
        if stroke.modifiers.function {
            return Err(format!("keys: lumen can't see the fn key, in {keys:?}"));
        }
        let key = stroke.key.as_str();
        let function = key.strip_prefix('f').is_some_and(|n| n.parse::<u8>().is_ok_and(|n| (1..=35).contains(&n)));
        if key.chars().count() != 1 && !function && !KEY_NAMES.contains(&key) {
            return Err(format!("keys: lumen doesn't know the key {key:?} in {keys:?}"));
        }
        strokes.push((stroke.modifiers, stroke.key));
    }
    if strokes.is_empty() {
        return Err("keys: a key with no name".into());
    }
    Ok(strokes)
}

#[cfg(test)]
fn check_keys(keys: &str) -> Result<(), String> {
    parse(keys).map(|_| ())
}

fn overlap(a: &[(Modifiers, String)], b: &[(Modifiers, String)]) -> bool {
    let shorter = a.len().min(b.len());
    a[..shorter] == b[..shorter]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_default_key_is_a_key_and_its_action_has_a_name() {
        for &(keys, name) in DEFAULTS {
            assert!(check_keys(keys).is_ok(), "{keys}");
            assert!(named(name).is_some(), "{name}");
        }
    }

    #[test]
    fn keys_are_the_same_however_they_are_written() {
        assert_eq!(parse("ctrl-shift-t"), parse("shift-ctrl-t"));
        assert_eq!(parse("ctrl-shift-t"), parse("ctrl-T"));
        assert_ne!(parse("ctrl-t"), parse("ctrl-shift-t"));
        assert_eq!(parse("ctrl-k ctrl-c").unwrap().len(), 2);
    }

    #[test]
    fn a_key_that_begins_a_longer_binding_is_left_out() {
        let keys = |text: &str| parse(text).unwrap();
        assert!(overlap(&keys("ctrl-shift-t ctrl-c"), &keys("ctrl-shift-t")));
        assert!(overlap(&keys("ctrl-shift-t"), &keys("ctrl-shift-t ctrl-c")));
        assert!(overlap(&keys("ctrl-shift-t"), &keys("shift-ctrl-t")));
        assert!(!overlap(&keys("ctrl-k ctrl-c"), &keys("ctrl-shift-t")));
    }

    #[test]
    fn a_key_lumen_doesnt_know_is_an_error() {
        assert!(check_keys("ctrl-shift-entr").is_err());
        assert!(check_keys("ctrl-shift-").is_err());
        // the minus key is a second dash
        assert!(check_keys("ctrl--").is_ok());
        assert!(check_keys("").is_err());
        assert!(check_keys("ctrl-shift-enter").is_ok());
        assert!(check_keys("f12").is_ok());
        assert!(check_keys("alt-[").is_ok());
        assert!(check_keys("super-t").is_ok());
        assert!(check_keys("fn-f1").is_err());
    }
}
