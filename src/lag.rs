//! Where the time goes between a key and the frame that shows it.
//!
//! Emits the exact JSONL event schema expected by `scripts/lag.py` whenever built
//! with `--features lag` and started with `LUMEN_LAG=<file>`. With `LUMEN_LAG_DRIVE=1`,
//! types the fixed [`SCENARIO`] into the active pane and quits.
//!
//! Without the feature, every function compiles to a no-op.

#[cfg(feature = "lag")]
pub use on::*;

#[cfg(not(feature = "lag"))]
pub use off::*;

#[cfg(not(feature = "lag"))]
mod off {
    use std::time::{Duration, Instant};

    use crate::pty::WakeSignal;
    use crate::ui_types::Keystroke;

    #[allow(dead_code)]
    pub fn enabled() -> bool {
        false
    }
    pub fn start() {}
    pub fn start_driver(_: WakeSignal) {}
    pub fn take_driven_keys() -> (Vec<String>, bool) {
        (Vec::new(), false)
    }
    pub fn flush() {}
    pub fn key(_: &Keystroke, _: bool) {}
    pub fn sent(_: usize) {}
    pub fn written(_: usize) {}
    pub fn read(_: Instant, _: usize) {}
    pub fn woke() {}
    pub fn signal(_: Instant, _: bool) {}
    pub fn poll_span(_: Instant, _: Instant, _: &'static str) {}
    pub fn paint(_: &Paint) {}
    pub fn frame(_: &FrameRecord) {}

    #[allow(dead_code)]
    pub struct Paint {
        pub pane: u64,
        pub start: Instant,
        pub cursor: Option<(usize, usize)>,
        pub drawn: Option<(f32, f32)>,
        pub moving: bool,
        pub content: u64,
    }

    #[allow(dead_code)]
    pub struct FrameRecord {
        pub window: u64,
        pub dirty_at: Option<Instant>,
        pub invalidations: u32,
        pub signal_at: Option<Instant>,
        pub draw_start: Instant,
        pub draw_end: Instant,
        pub prepaint: Duration,
        pub paint: Duration,
        pub refresh: Option<Duration>,
        pub present_start: Instant,
        pub present_end: Instant,
    }
}

#[cfg(feature = "lag")]
mod on {
    use std::fmt::Write as _;
    use std::fs::File;
    use std::io::{BufWriter, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use crate::pty::WakeSignal;
    use crate::ui_types::Keystroke;

    static ON: AtomicBool = AtomicBool::new(false);
    static BASE: OnceLock<Instant> = OnceLock::new();
    static NOTED: Mutex<Vec<(Instant, String)>> = Mutex::new(Vec::new());
    static WRITER: Mutex<Option<BufWriter<File>>> = Mutex::new(None);
    static DRIVEN: Mutex<(Vec<String>, bool)> = Mutex::new((Vec::new(), false));

    pub fn enabled() -> bool {
        ON.load(Ordering::Relaxed)
    }

    pub fn start() {
        let Some(path) = std::env::var_os("LUMEN_LAG").filter(|p| !p.is_empty()) else { return };
        let file = match File::create(&path) {
            Ok(file) => file,
            Err(e) => {
                eprintln!("lumen: can't write the lag record to {}: {e}", path.to_string_lossy());
                return;
            },
        };
        BASE.get_or_init(Instant::now);
        let mut out = BufWriter::new(file);
        let _ = writeln!(
            out,
            r#"{{"e":"start","t":0,"version":"{}","drive":{}}}"#,
            env!("CARGO_PKG_VERSION"),
            std::env::var_os("LUMEN_LAG_DRIVE").is_some()
        );
        *WRITER.lock().unwrap() = Some(out);
        ON.store(true, Ordering::Relaxed);
        let _ = std::thread::Builder::new().name("lag-record".into()).spawn(|| {
            loop {
                std::thread::sleep(Duration::from_millis(50));
                flush();
            }
        });
        eprintln!("lumen: writing the lag record to {}", path.to_string_lossy());
    }

    pub fn flush() {
        let mut guard = WRITER.lock().unwrap();
        let Some(out) = guard.as_mut() else { return };
        let mut lines = std::mem::take(&mut *NOTED.lock().unwrap());
        if lines.is_empty() {
            return;
        }
        lines.sort_by_key(|(at, _)| *at);
        for (at, line) in lines {
            let _ = writeln!(out, r#"{{"t":{},{line}}}"#, us(at));
        }
        let _ = out.flush();
    }

    fn us(at: Instant) -> u64 {
        at.saturating_duration_since(*BASE.get().unwrap()).as_micros() as u64
    }

    fn note_at(at: Instant, line: String) {
        NOTED.lock().unwrap().push((at, line));
    }

    fn note(line: String) {
        note_at(Instant::now(), line);
    }

    fn json(text: &str) -> String {
        serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
    }

    fn opt(at: Option<Instant>) -> String {
        at.map_or_else(|| "null".into(), |at| us(at).to_string())
    }

    pub fn key(keystroke: &Keystroke, repeat: bool) {
        if !enabled() {
            return;
        }
        let m = &keystroke.modifiers;
        let chord = m.control || m.alt || m.platform;
        let name = if !chord && keystroke.key.chars().count() == 1 {
            "char".to_string()
        } else {
            let mut name = String::new();
            for (held, prefix) in [(m.control, "ctrl-"), (m.alt, "alt-"), (m.platform, "super-"), (m.shift, "shift-")] {
                if held {
                    name.push_str(prefix);
                }
            }
            name.push_str(&keystroke.key);
            name
        };
        note(format!(r#""e":"key","key":{},"repeat":{repeat}"#, json(&name)));
    }

    pub fn sent(bytes: usize) {
        if enabled() {
            note(format!(r#""e":"sent","bytes":{bytes}"#));
        }
    }

    pub fn written(bytes: usize) {
        if enabled() {
            note(format!(r#""e":"written","bytes":{bytes}"#));
        }
    }

    pub fn read(start: Instant, bytes: usize) {
        if enabled() {
            note(format!(r#""e":"read","bytes":{bytes},"from":{}"#, us(start)));
        }
    }

    pub fn woke() {
        if enabled() {
            note(r#""e":"wake""#.to_string());
        }
    }

    pub fn signal(at: Instant, native: bool) {
        if enabled() {
            let src = if native { "native" } else { "local" };
            note_at(at, format!(r#""e":"signal","at":{},"source":"{src}""#, us(at)));
        }
    }

    /// Logs any main-thread task slice lasting >= 2 ms (matching `scripts/lag.py`'s stall threshold).
    pub fn poll_span(start: Instant, end: Instant, at: &'static str) {
        if enabled() && end.saturating_duration_since(start) >= Duration::from_millis(2) {
            note_at(start, format!(r#""e":"poll","end":{},"at":{}"#, us(end), json(at)));
        }
    }

    pub struct Paint {
        pub pane: u64,
        pub start: Instant,
        pub cursor: Option<(usize, usize)>,
        pub drawn: Option<(f32, f32)>,
        pub moving: bool,
        pub content: u64,
    }

    pub fn paint(paint: &Paint) {
        if !enabled() {
            return;
        }
        let mut line = format!(
            r#""e":"paint","pane":{},"from":{},"moving":{},"content":"{:016x}""#,
            paint.pane,
            us(paint.start),
            paint.moving,
            paint.content
        );
        if let Some((col, row)) = paint.cursor {
            let _ = write!(line, r#","col":{col},"row":{row}"#);
        }
        if let Some((x, y)) = paint.drawn {
            let _ = write!(line, r#","x":{x:.3},"y":{y:.3}"#);
        }
        note(line);
    }

    pub struct FrameRecord {
        pub window: u64,
        pub dirty_at: Option<Instant>,
        pub invalidations: u32,
        pub signal_at: Option<Instant>,
        pub draw_start: Instant,
        pub draw_end: Instant,
        pub prepaint: Duration,
        pub paint: Duration,
        pub refresh: Option<Duration>,
        pub present_start: Instant,
        pub present_end: Instant,
    }

    pub fn frame(f: &FrameRecord) {
        if !enabled() {
            return;
        }
        note_at(
            f.draw_start,
            format!(
                concat!(
                    r#""e":"frame","window":{},"dirty":{},"invalidations":{},"signal":{},"#,
                    r#""draw_end":{},"layout":0,"prepaint":{},"paint":{},"refresh":{},"#,
                    r#""present":{},"presented":{},"animation":null"#
                ),
                f.window,
                opt(f.dirty_at),
                f.invalidations,
                opt(f.signal_at),
                us(f.draw_end),
                f.prepaint.as_micros() as u64,
                f.paint.as_micros() as u64,
                f.refresh.map_or_else(|| "null".into(), |d| (d.as_micros() as u64).to_string()),
                us(f.present_start),
                us(f.present_end),
            ),
        );
    }

    enum Step {
        Type(&'static str, u64),
        Press(&'static str, usize, u64),
        Wait(u64),
    }

    /// Exact scripted scenario shared across v0.8.0, Option C, and Option B benchmarks.
    const SCENARIO: &[Step] = &[
        Step::Wait(2500),
        Step::Type("echo the quick brown fox jumps over the lazy dog", 85),
        Step::Wait(500),
        Step::Press("ctrl-backspace", 6, 300),
        Step::Wait(500),
        Step::Press("ctrl-u", 1, 0),
        Step::Wait(300),
        Step::Type("printf '%s\\n' alpha beta gamma delta epsilon", 40),
        Step::Wait(500),
        Step::Press("ctrl-u", 1, 0),
        Step::Wait(300),
        Step::Type("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", 33),
        Step::Wait(300),
        Step::Press("backspace", 30, 33),
        Step::Wait(500),
        Step::Press("ctrl-u", 1, 0),
        Step::Wait(800),
    ];

    pub fn start_driver(wake: WakeSignal) {
        if !enabled() || std::env::var_os("LUMEN_LAG_DRIVE").is_none() {
            return;
        }
        let _ = std::thread::Builder::new().name("lag-driver".into()).spawn(move || {
            for step in SCENARIO {
                let (keys, gap): (Vec<String>, u64) = match step {
                    Step::Wait(ms) => {
                        std::thread::sleep(Duration::from_millis(*ms));
                        continue;
                    },
                    Step::Type(text, gap) => {
                        (text.chars().map(|c| if c == ' ' { "space".into() } else { c.to_string() }).collect(), *gap)
                    },
                    Step::Press(key, times, gap) => (vec![key.to_string(); *times], *gap),
                };
                for (i, key) in keys.into_iter().enumerate() {
                    if i > 0 && gap > 0 {
                        std::thread::sleep(Duration::from_millis(gap));
                    }
                    DRIVEN.lock().unwrap().0.push(key);
                    wake.notify();
                }
            }
            DRIVEN.lock().unwrap().1 = true;
            wake.notify();
        });
    }

    pub fn take_driven_keys() -> (Vec<String>, bool) {
        let mut g = DRIVEN.lock().unwrap();
        let keys = std::mem::take(&mut g.0);
        (keys, g.1)
    }
}
