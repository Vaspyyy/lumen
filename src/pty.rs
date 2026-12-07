//! Native Linux POSIX PTY spawning, zero-hop direct input writes, and single-pass
//! reader loop feeding `crate::vt::Parser` inline.

use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use polling::{Event, Events, PollMode, Poller};

use crate::commands;
use crate::graphics::{self, Graphics};
use crate::vt::{COLOR_COUNT, Callbacks, Parser, Term, TermEvent, TermMode, VteRgb, WindowSize};

const READ_BUF_BYTES: usize = 0x10000;
/// Maximum bytes parsed while holding `term` lock before yielding to a waiting painter.
const MAX_LOCKED_READ: usize = 0x10000;
/// Wait bound for DEC 2026 synchronized output (`?2026h` .. `?2026l`).
const SYNC_TIMEOUT: Duration = Duration::from_millis(16);

const PTY_KEY: usize = 1;

/// Global wakeup `eventfd` registered with the main window event loop so PTY output,
/// config reloads, IPC launches, and lag-driver timers wake `epoll_wait` with 0 idle polling.
#[derive(Clone)]
pub struct WakeSignal {
    fd: Arc<OwnedFd>,
    armed: Arc<AtomicBool>,
}

impl WakeSignal {
    pub fn new() -> io::Result<Self> {
        // SAFETY: `eventfd` with `EFD_NONBLOCK | EFD_CLOEXEC` is standard Linux syscall.
        let raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `raw` is a freshly created valid owned descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Self { fd: Arc::new(fd), armed: Arc::new(AtomicBool::new(false)) })
    }

    #[inline]
    pub fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }

    #[inline]
    pub fn notify(&self) {
        if !self.armed.swap(true, Ordering::AcqRel) {
            let val: u64 = 1;
            // SAFETY: writing 8 bytes to a valid `eventfd`.
            unsafe {
                let _ = libc::write(self.fd.as_raw_fd(), (&val as *const u64).cast(), 8);
            }
        }
    }

    #[inline]
    pub fn drain(&self) {
        self.armed.store(false, Ordering::Release);
        let mut buf: u64 = 0;
        // SAFETY: reading 8 bytes from a valid non-blocking `eventfd`.
        unsafe {
            let _ = libc::read(self.fd.as_raw_fd(), (&mut buf as *mut u64).cast(), 8);
        }
    }
}

/// Shared lock-free terminal status read on the UI thread without locking `Term`.
pub struct SharedState {
    pub generation: AtomicU64,
    pub mode: AtomicU32,
    pub commands_dirty: AtomicBool,
    pub has_commands: AtomicBool,
    pub wakeup_pending: AtomicBool,
    pub events: Mutex<Vec<TermEvent>>,
    wake: WakeSignal,
}

impl SharedState {
    pub fn new(initial_mode: u32, wake: WakeSignal) -> Self {
        Self {
            generation: AtomicU64::new(1),
            mode: AtomicU32::new(initial_mode),
            commands_dirty: AtomicBool::new(false),
            has_commands: AtomicBool::new(false),
            wakeup_pending: AtomicBool::new(false),
            events: Mutex::new(Vec::new()),
            wake,
        }
    }

    #[inline]
    pub fn signal_wakeup(&self) {
        if !self.wakeup_pending.swap(true, Ordering::AcqRel) {
            self.wake.notify();
        }
    }

    #[inline]
    pub fn push_event(&self, event: TermEvent) {
        self.events.lock().push(event);
        self.wake.notify();
    }
}

/// Program specification for spawning a child on a PTY.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shell {
    pub program: String,
    pub args: Vec<String>,
}

impl Shell {
    pub fn new(program: String, args: Vec<String>) -> Self {
        Self { program, args }
    }
}

/// Owned master PTY fd + child process pid.
pub struct PtyHandle {
    master: Arc<OwnedFd>,
    child_pid: u32,
}

impl PtyHandle {
    pub fn spawn(
        shell: Option<Shell>,
        cwd: Option<&Path>,
        env: &HashMap<String, String>,
        size: WindowSize,
    ) -> io::Result<Self> {
        let ws = libc::winsize {
            ws_row: size.num_lines.max(1),
            ws_col: size.num_cols.max(1),
            ws_xpixel: size.num_cols.saturating_mul(size.cell_width),
            ws_ypixel: size.num_lines.saturating_mul(size.cell_height),
        };
        let mut master_raw: RawFd = -1;
        let mut slave_raw: RawFd = -1;
        // SAFETY: `openpty` writes two new fds on success and respects `ws`.
        if unsafe { libc::openpty(&mut master_raw, &mut slave_raw, std::ptr::null_mut(), std::ptr::null_mut(), &ws) }
            != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both descriptors were returned by `openpty`.
        let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
        let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };
        set_cloexec(master.as_raw_fd())?;
        set_cloexec(slave.as_raw_fd())?;
        set_nonblock(master.as_raw_fd())?;

        // Enable UTF-8 erase behavior in kernel line discipline (IUTF8).
        unsafe {
            let mut termios = std::mem::zeroed::<libc::termios>();
            if libc::tcgetattr(master.as_raw_fd(), &mut termios) == 0 {
                termios.c_iflag |= libc::IUTF8;
                let _ = libc::tcsetattr(master.as_raw_fd(), libc::TCSANOW, &termios);
            }
        }

        let (prog, argv_strings) = match shell {
            Some(s) => {
                let mut v = Vec::with_capacity(1 + s.args.len());
                v.push(s.program.clone());
                v.extend(s.args);
                (s.program, v)
            },
            None => {
                let default_shell = user_shell();
                (default_shell.clone(), vec![default_shell])
            },
        };
        let c_prog = CString::new(prog.as_str())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in program name"))?;
        let c_argv: Vec<CString> = argv_strings
            .iter()
            .map(|a| CString::new(a.as_str()))
            .collect::<Result<_, _>>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in argument"))?;
        let mut argv_ptrs: Vec<*const libc::c_char> = c_argv.iter().map(|s| s.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());

        let c_cwd = cwd
            .map(|p| CString::new(p.as_os_str().as_bytes()))
            .transpose()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in working directory"))?;

        // Build child environment by merging current process env with `env` overrides.
        let mut merged: HashMap<String, String> = std::env::vars().collect();
        for (k, v) in env {
            merged.insert(k.clone(), v.clone());
        }
        let c_env: Vec<CString> = merged.iter().filter_map(|(k, v)| CString::new(format!("{k}={v}")).ok()).collect();
        let mut env_ptrs: Vec<*const libc::c_char> = c_env.iter().map(|s| s.as_ptr()).collect();
        env_ptrs.push(std::ptr::null());

        // Pipe with CLOEXEC so the parent immediately learns if `chdir` or `execvpe` failed.
        let mut err_pipe = [-1 as RawFd; 2];
        // SAFETY: creating a standard CLOEXEC pipe.
        if unsafe { libc::pipe2(err_pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe2` initialized both descriptors.
        let err_read = unsafe { OwnedFd::from_raw_fd(err_pipe[0]) };
        let err_write = unsafe { OwnedFd::from_raw_fd(err_pipe[1]) };

        // SAFETY: Only async-signal-safe syscalls execute between `fork` and `execvpe`/`_exit`.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            // Child process.
            let write_err_and_exit = |errno: i32| -> ! {
                let bytes = errno.to_ne_bytes();
                unsafe {
                    let _ = libc::write(err_write.as_raw_fd(), bytes.as_ptr().cast(), bytes.len());
                    libc::_exit(127);
                }
            };
            unsafe {
                libc::setsid();
                if libc::ioctl(slave.as_raw_fd(), libc::TIOCSCTTY as _, 0) < 0 {
                    write_err_and_exit(errno());
                }
                libc::dup2(slave.as_raw_fd(), 0);
                libc::dup2(slave.as_raw_fd(), 1);
                libc::dup2(slave.as_raw_fd(), 2);
                // Reset signal handlers to defaults.
                for sig in [
                    libc::SIGCHLD,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTERM,
                    libc::SIGALRM,
                    libc::SIGPIPE,
                ] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                if let Some(ref dir) = c_cwd
                    && libc::chdir(dir.as_ptr()) != 0
                {
                    write_err_and_exit(errno());
                }
                // `master`, `slave`, `err_read`, `err_write` all have O_CLOEXEC.
                libc::execvpe(c_prog.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
                write_err_and_exit(errno());
            }
        }

        // Parent closes slave and error-pipe write end, then waits for EOF or exec errno.
        drop(slave);
        drop(err_write);
        let mut buf = [0u8; 4];
        let mut got = 0;
        while got < 4 {
            // SAFETY: reading from valid pipe descriptor.
            let n = unsafe { libc::read(err_read.as_raw_fd(), buf[got..].as_mut_ptr().cast(), 4 - got) };
            if n == 0 {
                break;
            }
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            got += n as usize;
        }
        if got == 4 {
            let code = i32::from_ne_bytes(buf);
            // Reap failed child so we never leave a zombie.
            unsafe {
                let mut status = 0;
                libc::waitpid(pid, &mut status, 0);
            }
            return Err(io::Error::from_raw_os_error(code));
        }

        Ok(Self { master: Arc::new(master), child_pid: pid as u32 })
    }

    pub fn child_pid(&self) -> u32 {
        self.child_pid
    }
}

/// Shared non-blocking PTY writer allowing immediate zero-hop `write()` from the UI thread.
pub struct PtyWriter {
    master: Arc<OwnedFd>,
    poller: Arc<Poller>,
    pending: Mutex<VecDeque<Vec<u8>>>,
    write_armed: AtomicBool,
    palette: Mutex<Box<[VteRgb; COLOR_COUNT]>>,
    window_size: Mutex<WindowSize>,
    cell_px: Mutex<(f32, f32)>,
    shutdown: AtomicBool,
}

impl PtyWriter {
    /// Writes bytes straight to the PTY master fd on the calling thread; queues any overflow
    /// and arms `POLLOUT` on the reader thread only on `WouldBlock`.
    pub fn write_now(&self, data: &[u8]) {
        if data.is_empty() || self.shutdown.load(Ordering::Relaxed) {
            return;
        }
        crate::lag::sent(data.len());
        let mut queue = self.pending.lock();
        let mut written_total = 0usize;
        if queue.is_empty() {
            let mut off = 0;
            while off < data.len() {
                match nonblock_write(self.master.as_raw_fd(), &data[off..]) {
                    Ok(0) => break,
                    Ok(n) => {
                        off += n;
                        written_total += n;
                    },
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        if written_total > 0 {
                            crate::lag::written(written_total);
                        }
                        return;
                    },
                }
            }
            if written_total > 0 {
                crate::lag::written(written_total);
            }
            if off < data.len() {
                queue.push_back(data[off..].to_vec());
                self.arm_write();
            }
        } else {
            queue.push_back(data.to_vec());
            self.arm_write();
        }
    }

    /// Writes query replies straight to the PTY master without recording a user `sent` event.
    pub fn write_reply(&self, data: &[u8]) {
        if data.is_empty() || self.shutdown.load(Ordering::Relaxed) {
            return;
        }
        let mut queue = self.pending.lock();
        if queue.is_empty() {
            let mut off = 0;
            while off < data.len() {
                match nonblock_write(self.master.as_raw_fd(), &data[off..]) {
                    Ok(0) => break,
                    Ok(n) => off += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => return,
                }
            }
            if off < data.len() {
                queue.push_back(data[off..].to_vec());
                self.arm_write();
            }
        } else {
            queue.push_back(data.to_vec());
            self.arm_write();
        }
    }

    fn flush_pending(&self) -> bool {
        let mut queue = self.pending.lock();
        let mut written_total = 0usize;
        while let Some(front) = queue.front_mut() {
            match nonblock_write(self.master.as_raw_fd(), front) {
                Ok(0) => break,
                Ok(n) => {
                    front.drain(..n);
                    written_total += n;
                    if front.is_empty() {
                        queue.pop_front();
                    }
                },
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => {
                    queue.clear();
                    break;
                },
            }
        }
        if written_total > 0 {
            crate::lag::written(written_total);
        }
        let empty = queue.is_empty();
        if empty {
            self.write_armed.store(false, Ordering::Release);
        }
        empty
    }

    fn arm_write(&self) {
        if !self.write_armed.swap(true, Ordering::AcqRel) {
            let _ = self.poller.notify();
        }
    }

    pub fn resize(&self, ws: WindowSize, cell_px: (f32, f32)) {
        *self.window_size.lock() = ws;
        *self.cell_px.lock() = cell_px;
        let win = libc::winsize {
            ws_row: ws.num_lines.max(1),
            ws_col: ws.num_cols.max(1),
            ws_xpixel: ws.num_cols.saturating_mul(ws.cell_width),
            ws_ypixel: ws.num_lines.saturating_mul(ws.cell_height),
        };
        // SAFETY: standard `TIOCSWINSZ` ioctl on valid master PTY descriptor.
        unsafe {
            let _ = libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &win);
        }
    }

    pub fn set_palette(&self, palette: Box<[VteRgb; COLOR_COUNT]>) {
        *self.palette.lock() = palette;
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.poller.notify();
    }
}

/// Spawns the dedicated single-pass PTY reader thread and returns its direct [`PtyWriter`].
#[allow(clippy::too_many_arguments)]
pub fn spawn_io(
    term: Arc<Mutex<Term>>,
    shared: Arc<SharedState>,
    palette: Box<[VteRgb; COLOR_COUNT]>,
    window_size: WindowSize,
    cell_px: (f32, f32),
    pty: PtyHandle,
    images: graphics::Shared,
    commands: commands::Shared,
) -> io::Result<Arc<PtyWriter>> {
    let poller = Arc::new(Poller::new()?);
    let master_fd = pty.master.as_raw_fd();
    // SAFETY: `pty.master` stays alive inside `writer` for the entire lifetime of the loop,
    // and we remove `master_fd` from `poller` before returning.
    unsafe {
        poller.add_with_mode(&pty.master, Event::readable(PTY_KEY), PollMode::Level)?;
    }
    let writer = Arc::new(PtyWriter {
        master: pty.master,
        poller: poller.clone(),
        pending: Mutex::new(VecDeque::new()),
        write_armed: AtomicBool::new(false),
        palette: Mutex::new(palette),
        window_size: Mutex::new(window_size),
        cell_px: Mutex::new(cell_px),
        shutdown: AtomicBool::new(false),
    });
    let child_pid = pty.child_pid;
    let loop_writer = writer.clone();

    std::thread::Builder::new().name(format!("pty-{child_pid}")).spawn(move || {
        run_loop(term, shared, loop_writer, poller, master_fd, child_pid, images, commands);
    })?;

    Ok(writer)
}

#[allow(clippy::too_many_arguments)]
fn run_loop(
    term: Arc<Mutex<Term>>,
    shared: Arc<SharedState>,
    writer: Arc<PtyWriter>,
    poller: Arc<Poller>,
    master_fd: RawFd,
    child_pid: u32,
    images: graphics::Shared,
    commands: commands::Shared,
) {
    let mut parser = Parser::new();
    let mut graphics = Graphics::new(images);
    let mut buf = vec![0u8; READ_BUF_BYTES];
    let mut events = Events::new();
    let mut sync_since: Option<Instant> = None;
    let mut sync_dirty = false;
    let mut deferred_apc: Vec<Vec<u8>> = Vec::new();
    let mut fed_bytes: usize = 0;
    let mut marks_active = false;
    let mut saw_cursor_up = false;
    let mut want_write = false;

    loop {
        if writer.shutdown.load(Ordering::Acquire) {
            break;
        }
        let need_write = writer.write_armed.load(Ordering::Acquire);
        if need_write != want_write {
            want_write = need_write;
            let ev = if want_write { Event::all(PTY_KEY) } else { Event::readable(PTY_KEY) };
            let _ = poller.modify_with_mode(&*writer.master, ev, PollMode::Level);
        }
        let timeout = sync_since.map(|since| SYNC_TIMEOUT.saturating_sub(since.elapsed()));
        events.clear();
        if let Err(e) = poller.wait(&mut events, timeout) {
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if writer.shutdown.load(Ordering::Acquire) {
            break;
        }

        if want_write && writer.flush_pending() {
            want_write = false;
            let _ = poller.modify_with_mode(&*writer.master, Event::readable(PTY_KEY), PollMode::Level);
        }

        // Flush synchronized output if the timeout expired while waiting for `?2026l`.
        if events.is_empty() {
            if sync_dirty && sync_since.is_some_and(|s| s.elapsed() >= SYNC_TIMEOUT) {
                sync_since = None;
                sync_dirty = false;
                shared.generation.fetch_add(1, Ordering::Release);
                shared.signal_wakeup();
            }
            continue;
        }

        let mut eof = false;
        let read_start = Instant::now();
        let mut total_read = 0usize;
        let mut any_changed = false;
        let mut commands_changed = false;
        let mut last_mode;

        let mut pending_off = 0usize;
        let mut pending_len = 0usize;

        'drain: loop {
            let mut locked_bytes = 0usize;
            let mut would_block = false;
            let mut guard = term.lock();
            loop {
                if pending_off >= pending_len {
                    match nonblock_read(master_fd, &mut buf) {
                        Ok(0) => {
                            eof = true;
                            break;
                        },
                        Ok(n) => {
                            total_read += n;
                            pending_off = 0;
                            pending_len = n;
                        },
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            would_block = true;
                            break;
                        },
                        Err(e) => {
                            // Linux returns EIO on the master PTY when the slave side closes.
                            if e.raw_os_error() == Some(libc::EIO) {
                                eof = true;
                            }
                            would_block = true;
                            break;
                        },
                    }
                }
                let slice = &buf[pending_off..pending_len];
                any_changed = true;
                let mut cb = PtyCallbacks {
                    writer: &writer,
                    shared: &shared,
                    commands: &commands,
                    deferred_apc: &mut deferred_apc,
                    fed_bytes: &mut fed_bytes,
                    marks_active: &mut marks_active,
                    saw_cursor_up: &mut saw_cursor_up,
                    commands_changed: &mut commands_changed,
                    last_pos: 0,
                };
                let consumed = parser.advance(&mut guard, slice, &mut cb);
                pending_off += consumed;
                locked_bytes += consumed;
                let tail = consumed.saturating_sub(cb.last_pos);
                if tail > 0 {
                    *cb.fed_bytes = cb.fed_bytes.saturating_add(tail);
                }
                if !deferred_apc.is_empty() && consumed < slice.len() {
                    // Final Kitty APC chunk ended mid-buffer: drop the lock to decode and apply at this exact cursor.
                    break;
                }
                if locked_bytes >= MAX_LOCKED_READ {
                    break;
                }
            }
            last_mode = guard.mode();
            shared.mode.store(last_mode.bits(), Ordering::Release);
            drop(guard);

            // Decode Kitty graphics images *outside* `term.lock()` so painting never stalls on PNG/zlib.
            if !deferred_apc.is_empty() {
                let cell = *writer.cell_px.lock();
                let mut steps = Vec::with_capacity(deferred_apc.len());
                for raw in deferred_apc.drain(..) {
                    if let Some(step) = graphics.receive(&raw) {
                        steps.push(step);
                    }
                }
                if !steps.is_empty() {
                    let mut guard = term.lock();
                    for step in steps {
                        if let Some(reply) = graphics.apply(step, &mut guard, cell) {
                            writer.write_reply(&reply);
                        }
                        fed_bytes = fed_bytes.saturating_add(graphics::MAX_ROWS);
                    }
                    last_mode = guard.mode();
                    shared.mode.store(last_mode.bits(), Ordering::Release);
                }
            }

            if (would_block || eof) && pending_off >= pending_len {
                break 'drain;
            }
        }

        if any_changed {
            let in_sync = last_mode.contains(TermMode::SYNC_UPDATE);
            crate::lag::read(read_start, total_read);
            if commands_changed {
                shared.commands_dirty.store(true, Ordering::Release);
            }
            if in_sync {
                sync_since.get_or_insert_with(Instant::now);
                sync_dirty = true;
            } else {
                sync_since = None;
                sync_dirty = false;
                shared.generation.fetch_add(1, Ordering::Release);
                shared.signal_wakeup();
            }
        }

        if eof {
            break;
        }
    }

    let _ = poller.delete(&*writer.master);
    // Tell the child to hang up if the pane closed before it exited, then reap without blocking forever.
    if writer.shutdown.load(Ordering::Acquire) {
        // SAFETY: sending SIGHUP to the child's process group / pid.
        unsafe {
            libc::kill(-(child_pid as libc::pid_t), libc::SIGHUP);
        }
    }
    unsafe {
        let mut status = 0;
        let _ = libc::waitpid(child_pid as libc::pid_t, &mut status, libc::WNOHANG);
    }
    shared.push_event(TermEvent::Exited);
}

struct PtyCallbacks<'a> {
    writer: &'a PtyWriter,
    shared: &'a SharedState,
    commands: &'a commands::Shared,
    deferred_apc: &'a mut Vec<Vec<u8>>,
    fed_bytes: &'a mut usize,
    marks_active: &'a mut bool,
    saw_cursor_up: &'a mut bool,
    commands_changed: &'a mut bool,
    last_pos: usize,
}

impl Callbacks for PtyCallbacks<'_> {
    #[inline]
    fn reply(&mut self, bytes: &[u8]) {
        self.writer.write_reply(bytes);
    }

    #[inline]
    fn event(&mut self, event: TermEvent) {
        self.shared.push_event(event);
    }

    fn osc_mark(&mut self, term: &mut Term, payload: &[u8], end_pos: usize) {
        let Some(mark) = commands::Mark::parse(payload) else {
            return;
        };
        *self.marks_active = true;
        *self.commands_changed = true;
        let mut log = self.commands.lock().unwrap();
        let delta = end_pos.saturating_sub(self.last_pos);
        self.last_pos = end_pos;
        let bytes = std::mem::take(self.fed_bytes).saturating_add(delta);
        log.wrote(bytes);
        if std::mem::take(self.saw_cursor_up) {
            log.note_cursor_up();
        }
        log.apply(mark, term);
        if !log.is_empty() {
            self.shared.has_commands.store(true, Ordering::Release);
        }
    }

    fn apc_graphics(&mut self, _term: &mut Term, payload: &[u8]) -> bool {
        self.deferred_apc.push(payload.to_vec());
        // Yield immediately on final chunks (`m != 1`) so placement happens at the exact cursor cell.
        let header = memchr::memchr(b';', payload).map_or(payload, |i| &payload[..i]);
        !header.split(|&b| b == b',').any(|kv| kv == b"m=1")
    }

    #[inline]
    fn cursor_moved_up(&mut self) {
        if *self.marks_active {
            *self.saw_cursor_up = true;
        }
    }

    fn palette_color(&self, index: usize) -> VteRgb {
        self.writer.palette.lock()[index]
    }

    #[inline]
    fn window_size(&self) -> WindowSize {
        *self.writer.window_size.lock()
    }
}

#[inline]
fn nonblock_read(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `fd` is a valid open descriptor and `buf` is writable.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
}

#[inline]
fn nonblock_write(fd: RawFd, buf: &[u8]) -> io::Result<usize> {
    // SAFETY: `fd` is a valid open descriptor and `buf` is readable.
    let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
    if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: standard fcntl on open descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn set_nonblock(fd: RawFd) -> io::Result<()> {
    // SAFETY: standard fcntl on open descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[inline]
fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(libc::ENOENT)
}

fn user_shell() -> String {
    if let Ok(shell) = std::env::var("SHELL")
        && !shell.is_empty()
    {
        return shell;
    }
    // SAFETY: reading the user's passwd entry for the shell path.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null()
            && !(*pw).pw_shell.is_null()
            && let Ok(s) = std::ffi::CStr::from_ptr((*pw).pw_shell).to_str()
            && !s.is_empty()
        {
            return s.to_string();
        }
    }
    "/bin/sh".into()
}
