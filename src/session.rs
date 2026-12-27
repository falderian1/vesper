//! Persistent session daemon and Unix-socket client (built-in multiplexer support).
//!
//! The daemon owns PTY masters and a raw output log per named session. A client
//! attaches over a control socket (handshake/resize/list/kill) plus a data socket
//! carrying the raw PTY byte stream; closing the client detaches and the daemon
//! keeps the shell alive. Reattaching replays the log so the Terminal state is
//! reconstructed before live output resumes.

use crate::term::{base64_decode, base64_encode};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const LOG_CAP: usize = 16 * 1024 * 1024;

pub fn socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("VESPER_SOCKET") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let dir = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .map(|d| PathBuf::from(d).join("vesper"))
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/vesper-{}", unsafe { libc::getuid() })));
    dir.join("sessions.sock")
}

fn runtime_dir_for(path: &Path) -> PathBuf {
    path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
}

pub struct RemotePty {
    pub data_fd: RawFd,
    pub ctrl: UnixStream,
    pub pid: i32,
    pub name: String,
}

impl RemotePty {
    pub fn resize(&mut self, cols: u16, rows: u16, cw: u16, ch: u16) {
        let _ = self.ctrl.write_all(format!("RESIZE {} {} {} {}\n", cols, rows, cw, ch).as_bytes());
    }
}

impl Drop for RemotePty {
    fn drop(&mut self) {
        if self.data_fd >= 0 {
            unsafe {
                libc::close(self.data_fd);
            }
            self.data_fd = -1;
        }
    }
}

fn read_line_stream(s: &mut UnixStream) -> io::Result<String> {
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    loop {
        let n = s.read(&mut b)?;
        if n == 0 {
            break;
        }
        buf.push(b[0]);
        if b[0] == b'\n' {
            break;
        }
        if buf.len() > 8192 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "session reply too long"));
        }
    }
    Ok(String::from_utf8_lossy(&buf).trim().to_string())
}

fn connect(path: &Path) -> io::Result<UnixStream> {
    UnixStream::connect(path)
}

pub fn ensure_daemon() -> io::Result<()> {
    let path = socket_path();
    if connect(&path).is_ok() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let _child = cmd.spawn()?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if connect(&path).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "session daemon did not start"))
}

fn request(path: &Path, line: &str) -> io::Result<String> {
    let mut s = connect(path)?;
    s.write_all(line.as_bytes())?;
    s.write_all(b"\n")?;
    read_line_stream(&mut s)
}

fn attach_at(
    path: &Path,
    name: &str,
    cols: u16,
    rows: u16,
    cw: u16,
    ch: u16,
    shell: Option<&str>,
    cwd: Option<&str>,
    command: Option<&str>,
) -> io::Result<RemotePty> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid session name"));
    }
    let b64 = |v: Option<&str>| {
        let text = v.unwrap_or("");
        if text.is_empty() {
            "-".to_string()
        } else {
            base64_encode(text.as_bytes())
        }
    };
    let mut ctrl = connect(path)?;
    let req = format!(
        "ATTACH {} {} {} {} {} {} {} {}\n",
        name,
        cols.max(1),
        rows.max(1),
        cw.max(1),
        ch.max(1),
        b64(shell),
        b64(cwd),
        b64(command)
    );
    ctrl.write_all(req.as_bytes())?;
    let reply = read_line_stream(&mut ctrl)?;
    let parts: Vec<&str> = reply.split_whitespace().collect();
    if parts.first().copied() != Some("OK") || parts.len() < 3 {
        return Err(io::Error::new(io::ErrorKind::Other, format!("attach failed: {}", reply)));
    }
    let pid = parts[1].parse::<i32>().unwrap_or(0);
    let token = parts[2].to_string();
    let mut data = connect(path)?;
    data.write_all(format!("DATA {}\n", token).as_bytes())?;
    let ok = read_line_stream(&mut data)?;
    if ok != "OK" {
        return Err(io::Error::new(io::ErrorKind::Other, format!("data attach failed: {}", ok)));
    }
    unsafe {
        for fd in [ctrl.as_raw_fd(), data.as_raw_fd()] {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            let fdflags = libc::fcntl(fd, libc::F_GETFD);
            if fdflags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, fdflags | libc::FD_CLOEXEC);
            }
        }
    }
    let data_fd = data.into_raw_fd();
    Ok(RemotePty { data_fd, ctrl, pid, name: name.to_string() })
}

pub fn attach(
    name: &str,
    cols: u16,
    rows: u16,
    cw: u16,
    ch: u16,
    shell: Option<&str>,
    cwd: Option<&str>,
    command: Option<&str>,
) -> io::Result<RemotePty> {
    ensure_daemon()?;
    attach_at(&socket_path(), name, cols, rows, cw, ch, shell, cwd, command)
}

pub fn list_sessions(path: &Path) -> io::Result<Vec<String>> {
    let mut s = connect(path)?;
    s.write_all(b"LIST\n")?;
    let mut out = Vec::new();
    loop {
        let line = read_line_stream(&mut s)?;
        if line == "END" {
            break;
        }
        if !line.is_empty() {
            out.push(line);
        }
    }
    Ok(out)
}

pub fn list_sessions_default() -> io::Result<Vec<String>> {
    list_sessions(&socket_path())
}

pub fn rename_session(old: &str, new: &str) -> io::Result<bool> {
    let reply = request(&socket_path(), &format!("RENAME {} {}", old, new))?;
    Ok(reply == "OK")
}

pub fn kill_session(name: &str) -> io::Result<bool> {
    let reply = request(&socket_path(), &format!("KILL {}", name))?;
    Ok(reply == "OK")
}

fn detach_client(fd: RawFd, conns: &mut HashMap<RawFd, Conn>, sessions: &mut HashMap<String, Session>) {
    let Some(conn) = conns.remove(&fd) else { return };
    unsafe {
        libc::close(fd);
    }
    match conn.role {
        Role::Control(name) => {
            if let Some(sess) = sessions.get_mut(&name) {
                sess.ctrl_fds.retain(|&f| f != fd);
            }
        }
        Role::Data(name) => {
            if let Some(sess) = sessions.get_mut(&name) {
                sess.data_fds.retain(|&f| f != fd);
            }
        }
        Role::Unknown => {}
    }
}

struct Conn {
    inbuf: Vec<u8>,
    outbuf: Vec<u8>,
    role: Role,
}

#[derive(Clone)]
enum Role {
    Unknown,
    Control(String),
    Data(String),
}

struct Session {
    pty: crate::pty::Pty,
    log: Vec<u8>,
    ctrl_fds: Vec<RawFd>,
    data_fds: Vec<RawFd>,
    in_pending: Vec<u8>,
    dead: bool,
    exit_code: Option<i32>,
}

fn queue_out(conns: &mut HashMap<RawFd, Conn>, fd: RawFd, bytes: &[u8]) {
    if let Some(c) = conns.get_mut(&fd) {
        c.outbuf.extend_from_slice(bytes);
    }
}

fn handle_line(
    line: &str,
    fd: RawFd,
    conns: &mut HashMap<RawFd, Conn>,
    sessions: &mut HashMap<String, Session>,
    tokens: &mut HashMap<String, String>,
    next_token: &mut u64,
) {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.is_empty() {
        return;
    }
    match parts[0] {
        "PING" => queue_out(conns, fd, b"OK\n"),
        "ATTACH" => {
            if parts.len() < 9 {
                queue_out(conns, fd, b"ERR args\n");
                return;
            }
            let name = parts[1].to_string();
            let cols: u16 = parts[2].parse().unwrap_or(80);
            let rows: u16 = parts[3].parse().unwrap_or(24);
            let cw: u16 = parts[4].parse().unwrap_or(8);
            let ch: u16 = parts[5].parse().unwrap_or(16);
            let decode = |s: &str| -> String {
                if s == "-" {
                    return String::new();
                }
                base64_decode(s)
                    .and_then(|b| String::from_utf8(b).ok())
                    .unwrap_or_default()
            };
            let shell = decode(parts[6]);
            let cwd = decode(parts[7]);
            let command = decode(parts[8]);
            if !sessions.contains_key(&name) {
                let shell_opt = if shell.is_empty() { None } else { Some(shell.as_str()) };
                let cwd_opt = if cwd.is_empty() { None } else { Some(cwd.as_str()) };
                let cmd_opt = if command.is_empty() { None } else { Some(command.as_str()) };
                match crate::pty::Pty::spawn(cols, rows, cw, ch, shell_opt, cwd_opt, cmd_opt) {
                    Ok(pty) => {
                        sessions.insert(
                            name.clone(),
                            Session {
                                pty,
                                log: Vec::new(),
                                ctrl_fds: Vec::new(),
                                data_fds: Vec::new(),
                                in_pending: Vec::new(),
                                dead: false,
                                exit_code: None,
                            },
                        );
                    }
                    Err(e) => {
                        queue_out(conns, fd, format!("ERR {}\n", e).as_bytes());
                        return;
                    }
                }
            }
            let pid = sessions.get(&name).map(|s| s.pty.pid).unwrap_or(0);
            if let Some(sess) = sessions.get_mut(&name) {
                sess.pty.resize(cols, rows, cw, ch);
                if !sess.ctrl_fds.contains(&fd) {
                    sess.ctrl_fds.push(fd);
                }
            }
            if let Some(c) = conns.get_mut(&fd) {
                c.role = Role::Control(name.clone());
            }
            *next_token += 1;
            let token = format!("{}-{}", name, *next_token);
            tokens.insert(token.clone(), name);
            queue_out(conns, fd, format!("OK {} {}\n", pid, token).as_bytes());
        }
        "DATA" => {
            if parts.len() < 2 {
                queue_out(conns, fd, b"ERR token\n");
                return;
            }
            let token = parts[1];
            let Some(name) = tokens.remove(token) else {
                queue_out(conns, fd, b"ERR token\n");
                detach_client(fd, conns, sessions);
                return;
            };
            if let Some(c) = conns.get_mut(&fd) {
                c.role = Role::Data(name.clone());
            }
            queue_out(conns, fd, b"OK\n");
            if let Some(sess) = sessions.get_mut(&name) {
                if !sess.data_fds.contains(&fd) {
                    sess.data_fds.push(fd);
                }
                let log = sess.log.clone();
                queue_out(conns, fd, &log);
            }
        }
        "RESIZE" => {
            if parts.len() >= 5 {
                let cols: u16 = parts[1].parse().unwrap_or(80);
                let rows: u16 = parts[2].parse().unwrap_or(24);
                let cw: u16 = parts[3].parse().unwrap_or(8);
                let ch: u16 = parts[4].parse().unwrap_or(16);
                let name = match &conns.get(&fd).map(|c| c.role.clone()) {
                    Some(Role::Control(n)) => Some(n.clone()),
                    _ => None,
                };
                if let Some(name) = name {
                    if let Some(sess) = sessions.get_mut(&name) {
                        sess.pty.resize(cols, rows, cw, ch);
                    }
                }
            }
        }
        "LIST" => {
            let mut out = String::new();
            for (name, s) in sessions.iter() {
                out.push_str(&format!(
                    "SESSION {} pid={} attached={} alive={}\n",
                    name,
                    s.pty.pid,
                    s.data_fds.len(),
                    !s.dead
                ));
            }
            out.push_str("END\n");
            queue_out(conns, fd, out.as_bytes());
        }
        "RENAME" => {
            if parts.len() < 3 {
                queue_out(conns, fd, b"ERR args\n");
                return;
            }
            let old = parts[1];
            let new = parts[2];
            let valid = !new.is_empty()
                && new.len() <= 64
                && new.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
            if !valid || sessions.contains_key(new) || !sessions.contains_key(old) {
                queue_out(conns, fd, b"ERR rename\n");
                return;
            }
            if let Some(sess) = sessions.remove(old) {
                sessions.insert(new.to_string(), sess);
            }
            for c in conns.values_mut() {
                match &mut c.role {
                    Role::Control(n) if n == old => *n = new.to_string(),
                    Role::Data(n) if n == old => *n = new.to_string(),
                    _ => {}
                }
            }
            for v in tokens.values_mut() {
                if v == old {
                    *v = new.to_string();
                }
            }
            queue_out(conns, fd, b"OK\n");
        }
        "KILL" => {
            if parts.len() < 2 {
                queue_out(conns, fd, b"ERR args\n");
                return;
            }
            let name = parts[1];
            if let Some(mut sess) = sessions.remove(name) {
                for dfd in sess.data_fds.drain(..) {
                    if let Some(c) = conns.remove(&dfd) {
                        unsafe {
                            libc::close(dfd);
                        }
                        let _ = c;
                    }
                }
                for cfd in sess.ctrl_fds.drain(..) {
                    if let Some(c) = conns.get_mut(&cfd) {
                        c.outbuf.extend_from_slice(b"KILLED\n");
                        c.role = Role::Unknown;
                    }
                }
                sess.pty.terminate();
                queue_out(conns, fd, b"OK\n");
            } else {
                queue_out(conns, fd, b"ERR unknown\n");
            }
        }
        _ => queue_out(conns, fd, b"ERR unknown\n"),
    }
}

pub fn run_daemon_at(path: &Path, stop: Option<Arc<AtomicBool>>) -> io::Result<()> {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    let dir = runtime_dir_for(path);
    std::fs::create_dir_all(&dir)?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    listener.set_nonblocking(true)?;
    let listen_fd = listener.as_raw_fd();
    let mut conns: HashMap<RawFd, Conn> = HashMap::new();
    let mut sessions: HashMap<String, Session> = HashMap::new();
    let mut tokens: HashMap<String, String> = HashMap::new();
    let mut next_token = 0u64;

    loop {
        if let Some(st) = &stop {
            if st.load(Ordering::Relaxed) {
                break;
            }
        }
        // reap exited children
        let mut status = 0;
        loop {
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid <= 0 {
                break;
            }
            for sess in sessions.values_mut() {
                if sess.pty.pid == pid {
                    sess.dead = true;
                    sess.exit_code = Some(crate::pty::exit_code_from_status(status));
                }
            }
        }

        enum Tag {
            Listener,
            Conn(RawFd),
            Pane(String),
        }
        let mut fds: Vec<libc::pollfd> = Vec::new();
        let mut tags: Vec<Tag> = Vec::new();
        fds.push(libc::pollfd { fd: listen_fd, events: libc::POLLIN, revents: 0 });
        tags.push(Tag::Listener);
        for (&fd, c) in conns.iter() {
            let events = libc::POLLIN | if c.outbuf.is_empty() { 0 } else { libc::POLLOUT };
            fds.push(libc::pollfd { fd, events, revents: 0 });
            tags.push(Tag::Conn(fd));
        }
        for (name, s) in sessions.iter() {
            if !s.dead {
                let events = libc::POLLIN | if s.in_pending.is_empty() { 0 } else { libc::POLLOUT };
                fds.push(libc::pollfd { fd: s.pty.master, events, revents: 0 });
                tags.push(Tag::Pane(name.clone()));
            }
        }
        let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 25) };
        if n > 0 {
            for (i, pfd) in fds.iter().enumerate() {
                if pfd.revents == 0 {
                    continue;
                }
                match &tags[i] {
                    Tag::Listener => loop {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let fd = stream.into_raw_fd();
                                let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                                if flags >= 0 {
                                    unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
                                }
                                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
                                conns.insert(
                                    fd,
                                    Conn { inbuf: Vec::new(), outbuf: Vec::new(), role: Role::Unknown },
                                );
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(_) => break,
                        }
                    },
                    Tag::Conn(fd) => {
                        let fdv = *fd;
                        if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                            detach_client(fdv, &mut conns, &mut sessions);
                            continue;
                        }
                        if pfd.revents & libc::POLLIN != 0 {
                            let mut buf = [0u8; 8192];
                            loop {
                                let r = unsafe { libc::read(fdv, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                                if r > 0 {
                                    let data = &buf[..r as usize];
                                    let role = conns.get(&fdv).map(|c| c.role.clone());
                                    match role {
                                        Some(Role::Data(name)) => {
                                            if let Some(sess) = sessions.get_mut(&name) {
                                                sess.in_pending.extend_from_slice(data);
                                            }
                                        }
                                        _ => {
                                            if let Some(c) = conns.get_mut(&fdv) {
                                                c.inbuf.extend_from_slice(data);
                                                let mut lines = Vec::new();
                                                while let Some(pos) = c.inbuf.iter().position(|&b| b == b'\n') {
                                                    let line = String::from_utf8_lossy(&c.inbuf[..pos]).trim().to_string();
                                                    c.inbuf.drain(..=pos);
                                                    lines.push(line);
                                                }
                                                for line in lines {
                                                    handle_line(&line, fdv, &mut conns, &mut sessions, &mut tokens, &mut next_token);
                                                }
                                            }
                                        }
                                    }
                                } else if r == 0 {
                                    detach_client(fdv, &mut conns, &mut sessions);
                                    break;
                                } else {
                                    let e = io::Error::last_os_error();
                                    if e.raw_os_error() == Some(libc::EAGAIN) || e.raw_os_error() == Some(libc::EINTR) {
                                        break;
                                    }
                                    detach_client(fdv, &mut conns, &mut sessions);
                                    break;
                                }
                            }
                        }
                        if pfd.revents & libc::POLLOUT != 0 {
                            if let Some(c) = conns.get_mut(&fdv) {
                                while !c.outbuf.is_empty() {
                                    let r = unsafe { libc::write(fdv, c.outbuf.as_ptr() as *const libc::c_void, c.outbuf.len()) };
                                    if r > 0 {
                                        c.outbuf.drain(..r as usize);
                                    } else {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    Tag::Pane(name) => {
                        let name = name.clone();
                        if pfd.revents & libc::POLLIN != 0 {
                            let mut buf = [0u8; 16384];
                            let master = match sessions.get(&name) {
                                Some(s) => s.pty.master,
                                None => continue,
                            };
                            loop {
                                let r = unsafe { libc::read(master, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
                                if r > 0 {
                                    if let Some(sess) = sessions.get_mut(&name) {
                                        sess.log.extend_from_slice(&buf[..r as usize]);
                                        if sess.log.len() > LOG_CAP {
                                            let excess = sess.log.len() - LOG_CAP;
                                            sess.log.drain(..excess);
                                        }
                                        let fds = sess.data_fds.clone();
                                        for dfd in fds {
                                            queue_out(&mut conns, dfd, &buf[..r as usize]);
                                        }
                                    }
                                } else if r == 0 {
                                    if let Some(sess) = sessions.get_mut(&name) {
                                        sess.dead = true;
                                    }
                                    break;
                                } else {
                                    let e = io::Error::last_os_error();
                                    if e.raw_os_error() == Some(libc::EAGAIN) || e.raw_os_error() == Some(libc::EINTR) {
                                        break;
                                    }
                                    if let Some(sess) = sessions.get_mut(&name) {
                                        sess.dead = true;
                                    }
                                    break;
                                }
                            }
                        }
                        if pfd.revents & libc::POLLOUT != 0 {
                            if let Some(sess) = sessions.get_mut(&name) {
                                while !sess.in_pending.is_empty() {
                                    let r = unsafe { libc::write(sess.pty.master, sess.in_pending.as_ptr() as *const libc::c_void, sess.in_pending.len()) };
                                    if r > 0 {
                                        sess.in_pending.drain(..r as usize);
                                    } else {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // flush queued control/data messages; notify exited sessions
        let names: Vec<String> = sessions.keys().cloned().collect();
        for name in names {
            if let Some(sess) = sessions.get_mut(&name) {
                if sess.dead && sess.exit_code.is_some() {
                    let msg = format!("EXIT {}\n", sess.exit_code.unwrap_or(0));
                    let fds = sess.ctrl_fds.clone();
                    for ctrl in fds {
                        queue_out(&mut conns, ctrl, msg.as_bytes());
                    }
                }
            }
        }
        for (&fd, c) in conns.iter_mut() {
            while !c.outbuf.is_empty() {
                let r = unsafe { libc::write(fd, c.outbuf.as_ptr() as *const libc::c_void, c.outbuf.len()) };
                if r > 0 {
                    c.outbuf.drain(..r as usize);
                } else {
                    break;
                }
            }
        }
        // remove dead sessions after their output is flushed
        let dead: Vec<String> = sessions
            .iter()
            .filter(|(_, s)| {
                s.dead
                    && s.data_fds
                        .iter()
                        .all(|fd| conns.get(fd).map(|c| c.outbuf.is_empty()).unwrap_or(true))
            })
            .map(|(n, _)| n.clone())
            .collect();
        for name in dead {
            if let Some(mut sess) = sessions.remove(&name) {
                for fd in sess.data_fds.drain(..) {
                    detach_client(fd, &mut conns, &mut sessions);
                }
                for fd in sess.ctrl_fds.drain(..) {
                    if let Some(c) = conns.get_mut(&fd) {
                        c.role = Role::Unknown;
                    }
                }
            }
        }
    }
    for (_, mut sess) in sessions {
        sess.pty.terminate();
    }
    let _ = std::fs::remove_file(path);
    Ok(())
}

pub fn daemon_main() -> io::Result<()> {
    run_daemon_at(&socket_path(), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_until(fd: RawFd, needle: &str, timeout_ms: u64) -> Vec<u8> {
        let start = Instant::now();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while start.elapsed() < Duration::from_millis(timeout_ms) {
            let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
            if n > 0 {
                out.extend_from_slice(&buf[..n as usize]);
                if String::from_utf8_lossy(&out).contains(needle) {
                    return out;
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        out
    }

    #[test]
    fn daemon_session_attach_detach_replay_list_and_kill() {
        let path = std::env::temp_dir().join(format!("vesper-session-test-{}.sock", std::process::id()));
        let stop = Arc::new(AtomicBool::new(false));
        let p = path.clone();
        let st = stop.clone();
        let th = std::thread::spawn(move || {
            let _ = run_daemon_at(&p, Some(st));
        });
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) && connect(&path).is_err() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut remote = attach_at(&path, "demo", 40, 10, 8, 16, Some("/bin/sh"), None, None).unwrap();
        let written = b"printf 'session-ok\\n'\n";
        let mut off = 0;
        while off < written.len() {
            let r = unsafe { libc::write(remote.data_fd, written[off..].as_ptr() as *const libc::c_void, written.len() - off) };
            if r > 0 {
                off += r as usize;
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let out = read_until(remote.data_fd, "session-ok", 2000);
        assert!(String::from_utf8_lossy(&out).contains("session-ok"));
        // Resize goes over the control socket.
        remote.resize(50, 12, 8, 16);
        // Detach: drop data fd (close) and ctrl; daemon keeps the session.
        unsafe {
            libc::close(remote.data_fd);
        }
        remote.data_fd = -1;
        drop(remote);
        std::thread::sleep(Duration::from_millis(50));
        // Reattach replays the log before live output.
        let mut remote2 = attach_at(&path, "demo", 40, 10, 8, 16, Some("/bin/sh"), None, None).unwrap();
        let replay = read_until(remote2.data_fd, "session-ok", 2000);
        assert!(String::from_utf8_lossy(&replay).contains("session-ok"));
        // Second concurrent window/client mirrors the same session.
        let mut remote3 = attach_at(&path, "demo", 40, 10, 8, 16, Some("/bin/sh"), None, None).unwrap();
        let replay3 = read_until(remote3.data_fd, "session-ok", 2000);
        assert!(String::from_utf8_lossy(&replay3).contains("session-ok"));
        let input2 = b"printf 'from-b\n'\n";
        let mut off2 = 0;
        while off2 < input2.len() {
            let r = unsafe { libc::write(remote3.data_fd, input2[off2..].as_ptr() as *const libc::c_void, input2.len() - off2) };
            if r > 0 { off2 += r as usize; } else { std::thread::sleep(Duration::from_millis(10)); }
        }
        let seen_a = read_until(remote2.data_fd, "from-b", 2000);
        let seen_b = read_until(remote3.data_fd, "from-b", 2000);
        assert!(String::from_utf8_lossy(&seen_a).contains("from-b"));
        assert!(String::from_utf8_lossy(&seen_b).contains("from-b"));
        let list = list_sessions(&path).unwrap();
        assert!(list.iter().any(|l| l.contains("demo") && l.contains("attached=2")), "{:?}", list);
        // Detach one client; the other and the session remain alive.
        unsafe {
            libc::close(remote3.data_fd);
        }
        remote3.data_fd = -1;
        drop(remote3);
        std::thread::sleep(Duration::from_millis(50));
        let list = list_sessions(&path).unwrap();
        assert!(list.iter().any(|l| l.contains("demo") && l.contains("attached=1")), "{:?}", list);
        assert_eq!(request(&path, "RENAME demo demo2").unwrap(), "OK");
        let list = list_sessions(&path).unwrap();
        assert!(list.iter().any(|l| l.contains("demo2")), "{:?}", list);
        let killed = request(&path, "KILL demo2").unwrap();
        assert_eq!(killed, "OK");
        unsafe {
            libc::close(remote2.data_fd);
        }
        remote2.data_fd = -1;
        stop.store(true, Ordering::Relaxed);
        let _ = th.join();
        let _ = std::fs::remove_file(&path);
    }
}
