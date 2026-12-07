//! One lumen for all windows: single-instance Unix socket IPC and `--daemon` support.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::pty::WakeSignal;
use crate::terminal::{Env, Spawn};
use crate::ui_types::GraphicalEnvironment;

const SOCKET: &str = "lumen.sock";
const LOCK: &str = "lumen.lock";
const PROTOCOL: u32 = 1;
const PATIENCE: Duration = Duration::from_secs(2);
const LONGEST: u64 = 1 << 20;
pub const UPDATE_CHECK: Duration = Duration::from_secs(5);

const NOT_PASSED: &[&str] = &[
    "XDG_ACTIVATION_TOKEN",
    "DESKTOP_STARTUP_ID",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    "TERM",
    "COLORTERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "WINDOWID",
    "ALACRITTY_WINDOW_ID",
];

/// What a launch asks the running lumen for.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    protocol: u32,
    version: String,
    pub cwd: Option<PathBuf>,
    pub command: Option<Vec<String>>,
    pub env: Vec<(String, String)>,
    pub window: bool,
    pub wait: bool,
    pub wayland_display: Option<String>,
    pub x11_display: Option<String>,
    pub xdg_runtime_dir: Option<String>,
    pub activation_token: Option<String>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "answer", rename_all = "lowercase")]
pub enum Answer {
    Opened,
    Ended,
    Refused { why: String },
    Failed { why: String },
}

pub fn refused(why: impl Into<String>) -> Answer {
    Answer::Refused { why: why.into() }
}

pub fn failed(why: impl Into<String>) -> Answer {
    Answer::Failed { why: why.into() }
}

fn passed(vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = vars
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(key, _)| !NOT_PASSED.contains(&key.as_str()))
        .collect();
    env.sort();
    env
}

pub fn launch_env(env: Vec<(String, String)>) -> Option<Env> {
    (env != passed(std::env::vars_os())).then(|| Arc::new(env))
}

fn socket(dir: &Path) -> PathBuf {
    dir.join(SOCKET)
}

pub fn send(stream: &mut UnixStream, message: &impl Serialize) -> std::io::Result<()> {
    let mut line = serde_json::to_string(message).map_err(std::io::Error::other)?;
    line.push('\n');
    stream.write_all(line.as_bytes())
}

fn receive<T: for<'de> Deserialize<'de>>(reader: &mut impl BufRead) -> Option<T> {
    let mut line = String::new();
    reader.take(LONGEST).read_line(&mut line).ok()?;
    serde_json::from_str(&line).ok()
}

fn receive_request(reader: &mut impl BufRead) -> Result<Request, Option<Answer>> {
    let value: serde_json::Value = receive(reader).ok_or(None)?;
    let protocol = value.get("protocol").and_then(serde_json::Value::as_u64);
    let version = value.get("version").and_then(serde_json::Value::as_str);
    if protocol != Some(PROTOCOL.into()) || version != Some(env!("CARGO_PKG_VERSION")) {
        return Err(Some(refused("another version of lumen")));
    }
    serde_json::from_value(value).map_err(|_| None)
}

/// Hands this launch to the lumen that runs, if one does and takes it.
pub fn hand_over(spawn: &Spawn, window: bool) -> Option<i32> {
    let dir = crate::phone::runtime_dir().ok()?;
    let mut stream = UnixStream::connect(socket(&dir)).ok()?;
    stream.set_read_timeout(Some(PATIENCE)).ok()?;
    stream.set_write_timeout(Some(PATIENCE)).ok()?;
    let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let request = Request {
        protocol: PROTOCOL,
        version: env!("CARGO_PKG_VERSION").into(),
        cwd: spawn.cwd.clone().or_else(|| std::env::current_dir().ok()),
        command: spawn.command.clone(),
        env: passed(std::env::vars_os()),
        window,
        wait: spawn.command.is_some(),
        wayland_display: var("WAYLAND_DISPLAY"),
        x11_display: var("DISPLAY"),
        xdg_runtime_dir: var("XDG_RUNTIME_DIR"),
        activation_token: var("XDG_ACTIVATION_TOKEN"),
    };
    send(&mut stream, &request).ok()?;
    let mut reader = BufReader::new(stream);
    match receive::<Answer>(&mut reader)? {
        Answer::Opened => {},
        Answer::Failed { why } => {
            eprintln!("lumen: {why}");
            return Some(1);
        },
        Answer::Refused { .. } | Answer::Ended => return None,
    }
    if !request.wait {
        return Some(0);
    }
    reader.get_ref().set_read_timeout(None).ok()?;
    Some(if receive::<Answer>(&mut reader) == Some(Answer::Ended) { 0 } else { 1 })
}

fn lock(file: &File, wait: bool) -> bool {
    let how = if wait { libc::LOCK_EX } else { libc::LOCK_EX | libc::LOCK_NB };
    // SAFETY: `flock` on an owned descriptor.
    unsafe { libc::flock(file.as_raw_fd(), how) == 0 }
}

fn peer_uid(stream: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `SO_PEERCRED` fills `ucred`.
    let got = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (got == 0).then_some(cred.uid)
}

/// Queue fed by the background socket acceptor thread and drained by the main event loop.
#[derive(Clone, Default)]
pub struct Inbox {
    pending: Arc<Mutex<Vec<(Request, UnixStream)>>>,
}

impl Inbox {
    pub fn drain(&self) -> Vec<(Request, UnixStream)> {
        let mut g = self.pending.lock();
        if g.is_empty() { Vec::new() } else { std::mem::take(&mut *g) }
    }
}

/// Starts listening on `$XDG_RUNTIME_DIR/lumen/lumen.sock` (blocking until this instance wins the lock).
pub fn serve(wake: WakeSignal) -> Option<Inbox> {
    let dir = crate::phone::runtime_dir().ok()?;
    let file = File::options().create(true).truncate(false).write(true).open(dir.join(LOCK)).ok()?;
    let inbox = Inbox::default();
    let pending = inbox.pending.clone();
    let path = socket(&dir);
    // SAFETY: `getuid` cannot fail.
    let uid = unsafe { libc::getuid() };
    std::thread::Builder::new()
        .name("launches".into())
        .spawn(move || {
            if !lock(&file, true) {
                return;
            }
            let _ = std::fs::remove_file(&path);
            let Ok(listener) = UnixListener::bind(&path) else { return };
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(stream) => stream,
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    },
                };
                if peer_uid(&stream) != Some(uid) {
                    continue;
                }
                let pending = pending.clone();
                let wake = wake.clone();
                let _ = std::thread::Builder::new().name("launch".into()).spawn(move || {
                    let _ = stream.set_read_timeout(Some(PATIENCE));
                    let _ = stream.set_write_timeout(Some(PATIENCE));
                    let mut reader = BufReader::new(stream);
                    let request = receive_request(&mut reader);
                    let mut stream = reader.into_inner();
                    match request {
                        Ok(request) => {
                            let _ = stream.set_read_timeout(None);
                            pending.lock().push((request, stream));
                            wake.notify();
                        },
                        Err(Some(answer)) => {
                            let _ = send(&mut stream, &answer);
                        },
                        Err(None) => {},
                    }
                });
            }
        })
        .ok()?;
    Some(inbox)
}

pub fn replaced() -> bool {
    std::fs::read_link("/proc/self/exe").is_ok_and(|exe| exe.to_string_lossy().ends_with(" (deleted)"))
}

pub fn same_display(display: &GraphicalEnvironment, request: &Request) -> bool {
    let ours = |value: &Option<std::ffi::OsString>| value.clone().filter(|value| !value.is_empty());
    let theirs = |value: &Option<String>| value.clone().filter(|value| !value.is_empty()).map(Into::into);
    match (ours(&display.wayland_display), theirs(&request.wayland_display)) {
        (Some(wayland), Some(other)) => {
            wayland == other && ours(&display.xdg_runtime_dir) == theirs(&request.xdg_runtime_dir)
        },
        _ => ours(&display.x11_display).is_some_and(|x11| Some(x11) == theirs(&request.x11_display)),
    }
}

pub fn given_up(stream: &UnixStream) -> bool {
    let mut byte = 0u8;
    // SAFETY: `MSG_PEEK | MSG_DONTWAIT` inspects readiness without consuming bytes.
    let got = unsafe {
        libc::recv(stream.as_raw_fd(), (&mut byte as *mut u8).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT)
    };
    got == 0 || (got < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_passes_its_environment_without_what_belongs_to_the_moment() {
        let vars = [("PATH", "/usr/bin"), ("XDG_ACTIVATION_TOKEN", "t"), ("TERM", "xterm"), ("HOME", "/home/a")];
        let env = passed(vars.iter().map(|(k, v)| ((*k).into(), (*v).into())));
        assert_eq!(env, vec![("HOME".into(), "/home/a".into()), ("PATH".into(), "/usr/bin".into())]);
    }

    #[test]
    fn requests_and_answers_are_one_line_each() {
        let request = Request {
            protocol: PROTOCOL,
            version: "1.0.0".into(),
            cwd: Some("/tmp".into()),
            command: Some(vec!["htop".into()]),
            env: vec![("A".into(), "b\nc".into())],
            window: false,
            wait: true,
            wayland_display: Some("wayland-1".into()),
            x11_display: None,
            xdg_runtime_dir: Some("/run/user/1000".into()),
            activation_token: Some("token".into()),
        };
        let line = serde_json::to_string(&request).unwrap();
        assert!(!line.contains('\n'));
        let back: Request = receive(&mut format!("{line}\n").as_bytes()).unwrap();
        assert_eq!(back, request);
        for answer in [Answer::Opened, Answer::Ended, refused("no"), failed("gone")] {
            let line = serde_json::to_string(&answer).unwrap();
            assert_eq!(receive::<Answer>(&mut format!("{line}\n").as_bytes()), Some(answer));
        }
    }

    #[test]
    fn a_launch_on_another_display_is_not_taken() {
        let request = |wayland: Option<&str>, x11: Option<&str>, runtime: &str| Request {
            protocol: PROTOCOL,
            version: String::new(),
            cwd: None,
            command: None,
            env: Vec::new(),
            window: false,
            wait: false,
            wayland_display: wayland.map(Into::into),
            x11_display: x11.map(Into::into),
            xdg_runtime_dir: Some(runtime.into()),
            activation_token: None,
        };
        let wayland = GraphicalEnvironment {
            wayland_display: Some("wayland-1".into()),
            x11_display: Some(":1".into()),
            xdg_runtime_dir: Some("/run/user/1000".into()),
            ..Default::default()
        };
        assert!(same_display(&wayland, &request(Some("wayland-1"), Some(":1"), "/run/user/1000")));
        assert!(same_display(&wayland, &request(Some("wayland-1"), None, "/run/user/1000")));
        assert!(!same_display(&wayland, &request(Some("wayland-2"), Some(":1"), "/run/user/1000")));
        assert!(!same_display(&wayland, &request(Some("wayland-1"), Some(":1"), "/run/user/1001")));
        assert!(same_display(&wayland, &request(None, Some(":1"), "/run/user/1000")));
        assert!(!same_display(&wayland, &request(None, Some(":2"), "/run/user/1000")));
        assert!(!same_display(&wayland, &request(None, None, "/run/user/1000")));
        let x11 = GraphicalEnvironment { x11_display: Some(":1".into()), ..Default::default() };
        assert!(same_display(&x11, &request(Some("wayland-1"), Some(":1"), "/run/user/1000")));
        assert!(!same_display(&x11, &request(Some("wayland-1"), None, "/run/user/1000")));
    }

    #[test]
    fn a_request_of_another_version_is_told_so_whatever_it_holds() {
        let line = r#"{"protocol":1,"version":"0.0.1","something":"new"}"#;
        assert_eq!(
            receive_request(&mut format!("{line}\n").as_bytes()),
            Err(Some(refused("another version of lumen")))
        );
        let line = r#"{"protocol":2,"version":"0.0.1"}"#;
        assert!(matches!(receive_request(&mut format!("{line}\n").as_bytes()), Err(Some(_))));
        assert_eq!(receive_request(&mut "not json\n".as_bytes()), Err(None));
    }
}
