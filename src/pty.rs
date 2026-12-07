//! The thread between a terminal and its program.
//!
//! It reads what the program prints, takes the images out of it (see
//! [`crate::graphics`]) and gives the rest to the terminal's parser, with
//! what a shell says about its commands taken on where it stands (see
//! [`crate::commands`]), and it writes what is typed. This is alacritty_terminal's event loop (Apache-2.0)
//! with that one step added: its own can't be told about escape sequences
//! the parser doesn't know.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener, OnResize, WindowSize};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::Term;
use alacritty_terminal::term::color::COUNT as COLOR_COUNT;
use alacritty_terminal::tty::{self, EventedPty, EventedReadWrite};
use alacritty_terminal::vte::ansi::{self, NamedColor, Rgb as VteRgb};
use polling::{Event as Interest, Events, PollMode, Poller};

use crate::graphics::{Filter, Graphics, Piece, Shared};
use crate::{commands, queries};

const READ_BUFFER: usize = 0x10_0000;
/// How much is parsed in one go before the window gets a turn at the grid.
const MAX_LOCKED_READ: usize = u16::MAX as usize;
/// What a read on a PTY fails with on Linux once the program has hung up.
const EIO: i32 = 5;
/// The keys alacritty_terminal registers the PTY and its child's exit under.
const PTY_READ_WRITE: usize = 0;
const PTY_CHILD_EVENT: usize = 1;

/// Atomic view of terminal state maintained on the PTY thread so UI callers avoid locking `Term`.
pub struct SharedState {
    pub generation: AtomicU64,
    pub mode: AtomicU32,
    pub has_commands: AtomicBool,
    pub commands_dirty: AtomicBool,
}

impl SharedState {
    pub fn new(initial_mode: u32) -> Self {
        Self {
            generation: AtomicU64::new(1),
            mode: AtomicU32::new(initial_mode),
            has_commands: AtomicBool::new(false),
            commands_dirty: AtomicBool::new(false),
        }
    }
}

enum Reply {
    Bytes(Cow<'static, [u8]>),
    Color(usize, Arc<dyn Fn(VteRgb) -> String + Sync + Send + 'static>),
    TextArea(Arc<dyn Fn(WindowSize) -> String + Sync + Send + 'static>),
}

/// Queue of terminal parser replies captured synchronously while the PTY thread parses output,
/// so CPR/DA/OSC color/size queries are written back directly on the PTY thread in exact FIFO order.
#[derive(Default)]
pub struct PtyReplies {
    has_pending: AtomicBool,
    queue: Mutex<Vec<Reply>>,
}

impl PtyReplies {
    pub fn push_pty_write(&self, text: String) {
        // Asked what it is, the engine answers as a VT102 ("?6c"). Programs that
        // wait for that answer (kitty's icat does, to know its other questions
        // are through) take only a longer one: a VT220 with color.
        let bytes: Cow<'static, [u8]> =
            if text == "\x1b[?6c" { Cow::Borrowed(b"\x1b[?62;22c") } else { Cow::Owned(text.into_bytes()) };
        self.queue.lock().unwrap().push(Reply::Bytes(bytes));
        self.has_pending.store(true, Ordering::Release);
    }

    pub fn push_color(&self, index: usize, format: Arc<dyn Fn(VteRgb) -> String + Sync + Send + 'static>) {
        self.queue.lock().unwrap().push(Reply::Color(index, format));
        self.has_pending.store(true, Ordering::Release);
    }

    pub fn push_text_area(&self, format: Arc<dyn Fn(WindowSize) -> String + Sync + Send + 'static>) {
        self.queue.lock().unwrap().push(Reply::TextArea(format));
        self.has_pending.store(true, Ordering::Release);
    }

    #[inline]
    fn has_pending(&self) -> bool {
        self.has_pending.load(Ordering::Acquire)
    }

    fn drain_into(&self, out: &mut Vec<Reply>) {
        out.clear();
        let mut guard = self.queue.lock().unwrap();
        out.append(&mut *guard);
        self.has_pending.store(false, Ordering::Release);
    }
}

pub enum Msg {
    /// Bytes for the program.
    Input(Cow<'static, [u8]>),
    /// The grid's new size, and a cell's exact size in pixels.
    Resize(WindowSize, (f32, f32)),
    /// Updated theme palette snapshot for direct OSC 4/10/11/12 query replies.
    Palette(Box<[VteRgb; COLOR_COUNT]>),
    Shutdown,
}

/// The way to reach a terminal's I/O thread.
#[derive(Clone)]
pub struct Sender {
    tx: mpsc::Sender<Msg>,
    poller: Arc<Poller>,
}

impl Sender {
    pub fn send(&self, msg: Msg) {
        if self.tx.send(msg).is_ok() {
            let _ = self.poller.notify();
        }
    }
}

pub struct IoLoop<L: EventListener> {
    poller: Arc<Poller>,
    pty: tty::Pty,
    rx: Receiver<Msg>,
    tx: mpsc::Sender<Msg>,
    terminal: Arc<FairMutex<Term<L>>>,
    listener: L,
    replies: Arc<PtyReplies>,
    shared: Arc<SharedState>,
    palette: Box<[VteRgb; COLOR_COUNT]>,
    window_size: WindowSize,
    filter: Filter,
    graphics: Graphics,
    /// What finds a shell's marks in the output, and the commands they tell of.
    marks: commands::Scanner,
    /// What finds the questions the parser leaves unanswered.
    queries: queries::Scanner,
    commands: commands::Shared,
    /// A cell's size in pixels, which an image's size in cells follows from.
    cell: (f32, f32),
}

enum StoredPiece {
    Held([u8; 2], u8),
    Slice(usize, usize),
    Command(Vec<u8>),
}

#[derive(Default)]
struct State {
    queue: VecDeque<Cow<'static, [u8]>>,
    /// What is being written, and how much of it has been.
    writing: Option<(Cow<'static, [u8]>, usize)>,
    parser: ansi::Processor,
    /// Reused scratch buffers for escape-sequence splitting and direct replies.
    pieces: Vec<StoredPiece>,
    queries: Vec<(usize, queries::Query)>,
    marks: Vec<(usize, commands::Mark)>,
    replies: Vec<Reply>,
}

impl<L: EventListener + Send + 'static> IoLoop<L> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        terminal: Arc<FairMutex<Term<L>>>,
        listener: L,
        replies: Arc<PtyReplies>,
        shared: Arc<SharedState>,
        palette: Box<[VteRgb; COLOR_COUNT]>,
        window_size: WindowSize,
        pty: tty::Pty,
        images: Shared,
        commands: commands::Shared,
        cell: (f32, f32),
    ) -> io::Result<IoLoop<L>> {
        let (tx, rx) = mpsc::channel();
        Ok(IoLoop {
            poller: Poller::new()?.into(),
            pty,
            rx,
            tx,
            terminal,
            listener,
            replies,
            shared,
            palette,
            window_size,
            filter: Filter::default(),
            graphics: Graphics::new(images),
            marks: commands::Scanner::default(),
            queries: queries::Scanner::default(),
            commands,
            cell,
        })
    }

    pub fn sender(&self) -> Sender {
        Sender { tx: self.tx.clone(), poller: self.poller.clone() }
    }

    /// Moves any pending parser replies captured during `parser.advance` into `state.queue`.
    #[inline]
    fn flush_replies(
        replies: &PtyReplies,
        palette: &[VteRgb; COLOR_COUNT],
        window_size: WindowSize,
        state: &mut State,
        term: &Term<L>,
    ) {
        if !replies.has_pending() {
            return;
        }
        replies.drain_into(&mut state.replies);
        for reply in state.replies.drain(..) {
            let bytes = match reply {
                Reply::Bytes(bytes) => bytes,
                Reply::Color(index, format) => {
                    let color = term.colors()[index].unwrap_or_else(|| {
                        palette.get(index).copied().unwrap_or(palette[NamedColor::Foreground as usize])
                    });
                    Cow::Owned(format(color).into_bytes())
                },
                Reply::TextArea(format) => Cow::Owned(format(window_size).into_bytes()),
            };
            if !bytes.is_empty() {
                state.queue.push_back(bytes);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn process_text(
        queries_scanner: &mut queries::Scanner,
        marks_scanner: &mut commands::Scanner,
        commands_log: &commands::Shared,
        shared: &SharedState,
        replies: &PtyReplies,
        palette: &[VteRgb; COLOR_COUNT],
        window_size: WindowSize,
        cell: (f32, f32),
        state: &mut State,
        term: &mut Term<L>,
        bytes: &[u8],
    ) {
        state.queries.clear();
        queries_scanner.feed(bytes, |end, query| state.queries.push((end, query)));
        let mut done = 0;
        let query_count = state.queries.len();
        for idx in 0..query_count {
            let (end, query) = state.queries[idx];
            let (applied, has_commands) = commands::advance_with(
                marks_scanner,
                commands_log,
                &mut state.parser,
                term,
                &bytes[done..end],
                &mut state.marks,
            );
            if applied {
                shared.commands_dirty.store(true, Ordering::Release);
            }
            if has_commands {
                shared.has_commands.store(true, Ordering::Release);
            }
            done = end;
            // the parser answers what was asked before this when it gets to it,
            // which is at the end of a synchronized update: that is now
            if state.parser.sync_bytes_count() > 0 {
                state.parser.stop_sync(term);
            }
            Self::flush_replies(replies, palette, window_size, state, term);
            state.queue.push_back(Cow::Owned(query.answer(cell).into_bytes()));
        }
        let (applied, has_commands) = commands::advance_with(
            marks_scanner,
            commands_log,
            &mut state.parser,
            term,
            &bytes[done..],
            &mut state.marks,
        );
        if applied {
            shared.commands_dirty.store(true, Ordering::Release);
        }
        if has_commands {
            shared.has_commands.store(true, Ordering::Release);
        }
        Self::flush_replies(replies, palette, window_size, state, term);
    }

    fn collect_pieces(filter: &mut Filter, pieces: &mut Vec<StoredPiece>, input: &[u8]) {
        let base = input.as_ptr() as usize;
        let end_addr = base + input.len();
        pieces.clear();
        filter.feed(input, |piece| match piece {
            Piece::Text(bytes) => {
                let addr = bytes.as_ptr() as usize;
                if addr >= base && addr + bytes.len() <= end_addr {
                    pieces.push(StoredPiece::Slice(addr - base, addr - base + bytes.len()));
                } else {
                    let mut held = [0u8; 2];
                    let len = bytes.len().min(2);
                    held[..len].copy_from_slice(&bytes[..len]);
                    pieces.push(StoredPiece::Held(held, len as u8));
                }
            },
            Piece::Command(command) => pieces.push(StoredPiece::Command(command)),
        });
    }

    /// Reads all there is to read. The grid is locked while it is parsed
    /// into, and let go of while an image is decoded.
    fn read(&mut self, state: &mut State, buf: &mut [u8]) -> io::Result<()> {
        let mut unprocessed = 0;
        let mut processed = 0;
        let started = Instant::now();
        // the next lock of the grid is this thread's
        let mut lease = Some(self.terminal.lease());
        let mut terminal = None;

        loop {
            match self.pty.reader().read(&mut buf[unprocessed..]) {
                Ok(0) if unprocessed == 0 => break,
                Ok(got) => unprocessed += got,
                Err(e) => match e.kind() {
                    ErrorKind::Interrupted | ErrorKind::WouldBlock => {
                        if unprocessed == 0 {
                            break;
                        }
                    },
                    _ => return Err(e),
                },
            }

            if terminal.is_none() {
                terminal = match self.terminal.try_lock_unfair() {
                    // the window is drawing: read on, unless the buffer is full
                    None if unprocessed >= READ_BUFFER => Some(self.terminal.lock_unfair()),
                    None => continue,
                    locked => locked,
                };
            }

            let chunk = &buf[..unprocessed];
            let mut offset = 0;
            while offset < chunk.len() {
                let step = if self.filter.is_text() && self.queries.is_text() && self.marks.is_text() {
                    let track_move_up = self.marks.is_active();
                    let (safe, moved_up) = scan_plain_prefix(&chunk[offset..], track_move_up);
                    if safe > 0 {
                        let term = terminal.get_or_insert_with(|| self.terminal.lock_unfair());
                        state.parser.advance(&mut **term, &chunk[offset..offset + safe]);
                        self.marks.record_fed(safe, moved_up);
                        Self::flush_replies(&self.replies, &self.palette, self.window_size, state, &**term);
                        offset += safe;
                        if offset == chunk.len() {
                            break;
                        }
                    }
                    interesting_span(&chunk[offset..])
                } else {
                    continuation_span(&chunk[offset..])
                };
                let slice = &chunk[offset..offset + step];
                let mut pieces = std::mem::take(&mut state.pieces);
                Self::collect_pieces(&mut self.filter, &mut pieces, slice);
                for piece in pieces.drain(..) {
                    match piece {
                        StoredPiece::Held(held, len) => {
                            let term = terminal.get_or_insert_with(|| self.terminal.lock_unfair());
                            Self::process_text(
                                &mut self.queries,
                                &mut self.marks,
                                &self.commands,
                                &self.shared,
                                &self.replies,
                                &self.palette,
                                self.window_size,
                                self.cell,
                                state,
                                &mut **term,
                                &held[..usize::from(len)],
                            );
                        },
                        StoredPiece::Slice(start, end) => {
                            let term = terminal.get_or_insert_with(|| self.terminal.lock_unfair());
                            Self::process_text(
                                &mut self.queries,
                                &mut self.marks,
                                &self.commands,
                                &self.shared,
                                &self.replies,
                                &self.palette,
                                self.window_size,
                                self.cell,
                                state,
                                &mut **term,
                                &slice[start..end],
                            );
                        },
                        StoredPiece::Command(command) => {
                            // reading an image takes a while: the window may have the grid meanwhile
                            terminal = None;
                            drop(lease.take());
                            let step = self.graphics.receive(&command);
                            lease = Some(self.terminal.lease());
                            if let Some(step) = step {
                                let term = terminal.get_or_insert_with(|| self.terminal.lock_unfair());
                                // Inside a synchronized update the parser holds the text back until
                                // the update ends. The image belongs between that text, so the
                                // update is ended here: in order matters more than all at once.
                                if state.parser.sync_bytes_count() > 0 {
                                    state.parser.stop_sync(&mut **term);
                                }
                                Self::flush_replies(&self.replies, &self.palette, self.window_size, state, &**term);
                                if let Some(said) = self.graphics.apply(step, &mut **term, self.cell) {
                                    state.queue.push_back(Cow::Owned(said));
                                }
                                // an image moves what stands above it up by its rows, for a few bytes
                                self.commands.lock().unwrap().wrote(crate::graphics::MAX_ROWS);
                            }
                        },
                    }
                }
                state.pieces = pieces;
                offset += step;
            }

            // Deliver query replies (CPR, DA, XTVERSION, OSC colors) immediately without
            // waiting for the rest of a 64 KiB read burst or a second epoll roundtrip.
            if state.writing.is_some() || !state.queue.is_empty() {
                write_pty(&mut self.pty, state)?;
            }

            processed += unprocessed;
            unprocessed = 0;
            if processed >= MAX_LOCKED_READ {
                break;
            }
        }
        let changed = state.parser.sync_bytes_count() < processed && processed > 0;
        if let Some(ref term) = terminal {
            self.shared.mode.store(term.mode().bits(), Ordering::Release);
        }
        if changed {
            self.shared.generation.fetch_add(1, Ordering::Release);
        }
        drop(terminal);
        drop(lease);
        if processed > 0 {
            crate::lag::read(started, processed);
        }

        // nothing to draw if all of it was inside a synchronized update
        if changed {
            self.listener.send_event(Event::Wakeup);
        }
        Ok(())
    }

    fn write(&mut self, state: &mut State) -> io::Result<()> {
        write_pty(&mut self.pty, state)
    }

    pub fn spawn(mut self) {
        let thread = std::thread::Builder::new().name("PTY reader".into());
        let _ = thread.spawn(move || {
            let mut state = State::default();
            let mut buf = vec![0u8; READ_BUFFER];
            let mut interest = Interest::readable(0);
            // SAFETY: the PTY outlives its registration, which is taken back before this returns
            if unsafe { self.pty.register(&self.poller, interest, PollMode::Level) }.is_err() {
                return;
            }
            let mut events = Events::with_capacity(NonZeroUsize::new(1024).unwrap());

            'run: loop {
                // a synchronized update that never ends is ended for it
                let timeout =
                    state.parser.sync_timeout().sync_timeout().map(|at| at.saturating_duration_since(Instant::now()));
                events.clear();
                if let Err(e) = self.poller.wait(&mut events, timeout) {
                    match e.kind() {
                        ErrorKind::Interrupted => continue,
                        _ => break,
                    }
                }

                let mut got_message = false;
                let mut got_input = false;
                while let Ok(message) = self.rx.try_recv() {
                    got_message = true;
                    match message {
                        Msg::Input(bytes) => {
                            state.queue.push_back(bytes);
                            got_input = true;
                        },
                        Msg::Resize(size, cell) => {
                            self.window_size = size;
                            self.cell = cell;
                            self.pty.on_resize(size);
                        },
                        Msg::Palette(palette) => self.palette = palette,
                        Msg::Shutdown => break 'run,
                    }
                }
                if events.is_empty() && !got_message {
                    {
                        let mut term = self.terminal.lock();
                        state.parser.stop_sync(&mut *term);
                        Self::flush_replies(&self.replies, &self.palette, self.window_size, &mut state, &*term);
                        self.shared.mode.store(term.mode().bits(), Ordering::Release);
                    }
                    self.shared.generation.fetch_add(1, Ordering::Release);
                    if (state.writing.is_some() || !state.queue.is_empty()) && self.write(&mut state).is_err() {
                        break 'run;
                    }
                    self.listener.send_event(Event::Wakeup);
                    let needs_write = state.writing.is_some() || !state.queue.is_empty();
                    if needs_write != interest.writable {
                        interest.writable = needs_write;
                        if self.pty.reregister(&self.poller, interest, PollMode::Level).is_err() {
                            break;
                        }
                    }
                    continue;
                }

                // Write newly queued keystrokes eagerly on the non-blocking PTY instead of
                // arming EPOLLOUT and paying an extra epoll_ctl + epoll_wait roundtrip.
                if got_input && !interest.writable && self.write(&mut state).is_err() {
                    break 'run;
                }

                for event in events.iter() {
                    match event.key {
                        PTY_CHILD_EVENT => {
                            if let Some(tty::ChildEvent::Exited(status)) = self.pty.next_child_event() {
                                if let Some(status) = status {
                                    self.listener.send_event(Event::ChildExit(status));
                                }
                                // what the program said last is still to be read
                                let _ = self.read(&mut state, &mut buf);
                                self.terminal.lock().exit();
                                self.shared.generation.fetch_add(1, Ordering::Release);
                                self.listener.send_event(Event::Wakeup);
                                break 'run;
                            }
                        },
                        PTY_READ_WRITE => {
                            if event.is_interrupt() {
                                continue;
                            }
                            if event.readable
                                && let Err(e) = self.read(&mut state, &mut buf)
                            {
                                // the program hung up: its exit is the next event
                                if e.raw_os_error() == Some(EIO) {
                                    continue;
                                }
                                break 'run;
                            }
                            if event.writable && self.write(&mut state).is_err() {
                                break 'run;
                            }
                        },
                        _ => {},
                    }
                }

                // Only watch EPOLLOUT when a non-blocking write actually left bytes behind.
                let needs_write = state.writing.is_some() || !state.queue.is_empty();
                if needs_write != interest.writable {
                    interest.writable = needs_write;
                    if self.pty.reregister(&self.poller, interest, PollMode::Level).is_err() {
                        break;
                    }
                }
            }
            let _ = self.pty.deregister(&self.poller);
        });
    }
}

/// Drains queued bytes to the non-blocking PTY writer until empty or `WouldBlock`.
fn write_pty(pty: &mut tty::Pty, state: &mut State) -> io::Result<()> {
    loop {
        let Some((bytes, written)) = state.writing.take().or_else(|| state.queue.pop_front().map(|b| (b, 0))) else {
            return Ok(());
        };
        match pty.writer().write(&bytes[written..]) {
            Ok(0) => {
                state.writing = Some((bytes, written));
                return Ok(());
            },
            Ok(n) if written + n < bytes.len() => {
                crate::lag::written(n);
                state.writing = Some((bytes, written + n))
            },
            Ok(n) => crate::lag::written(n),
            Err(e) => {
                state.writing = Some((bytes, written));
                return match e.kind() {
                    ErrorKind::Interrupted | ErrorKind::WouldBlock => Ok(()),
                    _ => Err(e),
                };
            },
        }
    }
}

/// Fast SWAR search for the first ESC (`0x1b`) byte in `bytes`.
#[inline]
fn find_esc(bytes: &[u8]) -> Option<usize> {
    const ESC_WORD: u64 = u64::from_ne_bytes([0x1b; 8]);
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;

    let mut offset = 0;
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_ne_bytes(chunk);
        let diff = word ^ ESC_WORD;
        let has_zero = diff.wrapping_sub(LO) & !diff & HI;
        if has_zero != 0 {
            let lane = if cfg!(target_endian = "little") {
                (has_zero.trailing_zeros() / 8) as usize
            } else {
                (has_zero.leading_zeros() / 8) as usize
            };
            return Some(offset + lane);
        }
        offset += 8;
    }
    remainder.iter().position(|&b| b == 0x1b).map(|pos| offset + pos)
}

/// Scans the longest prefix of `input` guaranteed to contain no Kitty graphics command,
/// no XTVERSION/CellSize query, no OSC command/notification mark, and no split prefix at EOF.
/// When `track_move_up` is true, also reports conservatively if any skipped escape could move the cursor up.
fn scan_plain_prefix(input: &[u8], track_move_up: bool) -> (usize, bool) {
    let mut i = 0;
    let mut may_move_up = false;
    while let Some(rel) = find_esc(&input[i..]) {
        let esc = i + rel;
        let Some(&next) = input.get(esc + 1) else {
            return (esc, may_move_up);
        };
        match next {
            b'[' => {
                let Some(&b2) = input.get(esc + 2) else {
                    return (esc, may_move_up);
                };
                if b2 == b'>' || b2 < 0x20 || b2 == 0x7f {
                    return (esc, may_move_up);
                }
                let advance_to = if b2 == b'1' {
                    let Some(&b3) = input.get(esc + 3) else {
                        return (esc, may_move_up);
                    };
                    if b3 == b'6' || b3 < 0x20 || b3 == 0x7f {
                        return (esc, may_move_up);
                    }
                    esc + 4
                } else {
                    esc + 3
                };
                if track_move_up && !may_move_up {
                    let mut j = esc + 2;
                    loop {
                        let Some(&byte) = input.get(j) else {
                            may_move_up = true;
                            break;
                        };
                        j += 1;
                        if (0x40..=0x7e).contains(&byte) {
                            if !matches!(
                                byte,
                                b'm' | b'K'
                                    | b'G'
                                    | b'C'
                                    | b'D'
                                    | b'B'
                                    | b'E'
                                    | b'X'
                                    | b'P'
                                    | b'@'
                                    | b'S'
                                    | b'h'
                                    | b'l'
                                    | b'n'
                                    | b'c'
                                    | b'q'
                                    | b't'
                            ) {
                                may_move_up = true;
                            }
                            break;
                        }
                        if matches!(byte, 0x1b | 0x18 | 0x1a) {
                            break;
                        }
                    }
                }
                i = advance_to;
            },
            b']' => {
                let Some(&b2) = input.get(esc + 2) else {
                    return (esc, may_move_up);
                };
                if matches!(b2, b'1' | b'7' | b'9') {
                    return (esc, may_move_up);
                }
                if b2 == 0x1b {
                    i = esc + 2;
                } else {
                    i = esc + 3;
                }
            },
            b'_' => {
                let Some(&b2) = input.get(esc + 2) else {
                    return (esc, may_move_up);
                };
                if b2 == b'G' {
                    return (esc, may_move_up);
                }
                if b2 == 0x1b {
                    i = esc + 2;
                } else {
                    if track_move_up {
                        may_move_up = true;
                    }
                    i = esc + 3;
                }
            },
            0x1b => {
                if track_move_up {
                    may_move_up = true;
                }
                i = esc + 1;
            },
            b'\\' => i = esc + 2,
            _ => {
                if track_move_up {
                    may_move_up = true;
                }
                i = esc + 2;
            },
        }
    }
    (input.len(), may_move_up)
}

/// Bounds a single interesting escape sequence starting at `input[0] == 0x1b` so the
/// caller drops right back into `scan_plain_prefix` instead of scanning the whole chunk 3 times.
fn interesting_span(input: &[u8]) -> usize {
    if input.len() < 3 || input[0] != 0x1b {
        return input.len();
    }
    match input[1] {
        b'[' => {
            let mut j = 2;
            while j < input.len() {
                let b = input[j];
                if (0x40..=0x7e).contains(&b) || matches!(b, 0x18 | 0x1a) {
                    return j + 1;
                }
                if b == 0x1b {
                    return j;
                }
                j += 1;
            }
            input.len()
        },
        b']' => {
            let mut j = 2;
            while j < input.len() {
                match input[j] {
                    0x07 | 0x18 | 0x1a => return j + 1,
                    0x1b => {
                        return if input.get(j + 1) == Some(&b'\\') {
                            j + 2
                        } else if j + 1 == input.len() {
                            input.len()
                        } else {
                            j
                        };
                    },
                    _ => j += 1,
                }
            }
            input.len()
        },
        b'_' => {
            let j = 3;
            if let Some(rel) = find_esc(&input[j..]) {
                let esc = j + rel;
                return if input.get(esc + 1) == Some(&b'\\') {
                    esc + 2
                } else if esc + 1 == input.len() {
                    input.len()
                } else {
                    esc
                };
            }
            input.len()
        },
        _ => 2.min(input.len()),
    }
}

/// Bounds the end of an in-progress escape sequence carried over from a prior read chunk.
fn continuation_span(input: &[u8]) -> usize {
    let mut j = 0;
    while j < input.len() {
        match input[j] {
            0x07 | 0x18 | 0x1a => return j + 1,
            0x1b => {
                return if input.get(j + 1) == Some(&b'\\') {
                    j + 2
                } else if j + 1 == input.len() {
                    input.len()
                } else {
                    (j).max(1)
                };
            },
            _ => j += 1,
        }
    }
    input.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the original three-scanner pipeline to verify single-pass splitting matches it bit for bit.
    fn reference_scan(chunks: &[&[u8]]) -> (Vec<u8>, Vec<Vec<u8>>, Vec<queries::Query>, Vec<commands::Mark>) {
        let mut filter = Filter::default();
        let mut qscan = queries::Scanner::default();
        let mut mscan = commands::Scanner::default();
        let mut text = Vec::new();
        let mut cmds = Vec::new();
        let mut qs = Vec::new();
        let mut ms = Vec::new();
        for chunk in chunks {
            filter.feed(chunk, |piece| match piece {
                Piece::Text(bytes) => {
                    text.extend_from_slice(bytes);
                    qscan.feed(bytes, |_, q| qs.push(q));
                    mscan.feed(bytes, |_, m| ms.push(m));
                },
                Piece::Command(cmd) => cmds.push(cmd),
            });
        }
        (text, cmds, qs, ms)
    }

    fn fast_scan(chunks: &[&[u8]]) -> (Vec<u8>, Vec<Vec<u8>>, Vec<queries::Query>, Vec<commands::Mark>) {
        let mut filter = Filter::default();
        let mut qscan = queries::Scanner::default();
        let mut mscan = commands::Scanner::default();
        let mut text = Vec::new();
        let mut cmds = Vec::new();
        let mut qs = Vec::new();
        let mut ms = Vec::new();
        for chunk in chunks {
            let mut offset = 0;
            while offset < chunk.len() {
                if filter.is_text() && qscan.is_text() && mscan.is_text() {
                    let (safe, _) = scan_plain_prefix(&chunk[offset..], true);
                    if safe > 0 {
                        text.extend_from_slice(&chunk[offset..offset + safe]);
                        offset += safe;
                        if offset == chunk.len() {
                            break;
                        }
                    }
                    let step = interesting_span(&chunk[offset..]);
                    filter.feed(&chunk[offset..offset + step], |piece| match piece {
                        Piece::Text(bytes) => {
                            text.extend_from_slice(bytes);
                            qscan.feed(bytes, |_, q| qs.push(q));
                            mscan.feed(bytes, |_, m| ms.push(m));
                        },
                        Piece::Command(cmd) => cmds.push(cmd),
                    });
                    offset += step;
                } else {
                    let step = continuation_span(&chunk[offset..]);
                    filter.feed(&chunk[offset..offset + step], |piece| match piece {
                        Piece::Text(bytes) => {
                            text.extend_from_slice(bytes);
                            qscan.feed(bytes, |_, q| qs.push(q));
                            mscan.feed(bytes, |_, m| ms.push(m));
                        },
                        Piece::Command(cmd) => cmds.push(cmd),
                    });
                    offset += step;
                }
            }
        }
        (text, cmds, qs, ms)
    }

    #[test]
    fn single_pass_matches_three_scanners_across_all_splits() {
        let stream = concat!(
            "plain text 0123456789 ",
            "\x1b[38;2;12;34;56mrgb\x1b[0m",
            "\x1b[1mbold\x1b[16t\x1b[>q\x1b[>0q",
            "\x1b[1\x076t",
            "\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x07",
            "\x1b]133;A\x07$ \x1b]133;B\x1b\\echo hi\x1b]133;C\x07",
            "\x1b]777;notify;hi;done\x07",
            "\x1b]9;ping\x07",
            "\x1b_Gi=1,a=q;AAAA\x1b\\",
            "\x1b_Xnotgfx\x1b\\",
            "\x1b\x1b[16t\x1b]\x1b]133;D;0\x07",
            "\x1b[6ntail",
        )
        .as_bytes();
        let expected = reference_scan(&[stream]);
        assert_eq!(fast_scan(&[stream]), expected);
        for cut in 1..stream.len() {
            let (a, b) = stream.split_at(cut);
            assert_eq!(fast_scan(&[a, b]), expected, "split at {cut}");
        }
        for size in [1, 2, 3, 5, 7, 13] {
            let pieces: Vec<&[u8]> = stream.chunks(size).collect();
            assert_eq!(fast_scan(&pieces), expected, "chunk size {size}");
        }
    }
}
