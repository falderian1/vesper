//! PTY spawn, non-blocking I/O, resize, child reaping. libc only.

use std::ffi::CString;
use std::io;
use std::os::unix::io::RawFd;
use std::path::PathBuf;
use std::ptr;

pub struct Pty {
    pub master: RawFd,
    pub pid: i32,
    pub dead: bool,
    pub remote: Option<crate::session::RemotePty>,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WinSize {
    ws_row: u16,
    ws_col: u16,
    ws_xpixel: u16,
    ws_ypixel: u16,
}

impl Pty {
    pub fn spawn(cols: u16, rows: u16, cell_w: u16, cell_h: u16, shell_override: Option<&str>, cwd: Option<&str>, command: Option<&str>) -> io::Result<Pty> {
        let (shell, argv0) = shell_command(shell_override);
        let base = shell.rsplit('/').next().unwrap_or("sh").to_string();
        let shell_c = CString::new(shell.as_str()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "shell path"))?;
        let argv0_c = CString::new(argv0.as_str()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "argv0"))?;
        let base_c = CString::new(base.clone()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "argv0"))?;
        let cwd_c = match cwd {
            Some(c) => Some(CString::new(c).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "cwd"))?),
            None => None,
        };
        let cmd_c = match command {
            Some(c) => Some(CString::new(c).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "command"))?),
            None => None,
        };
        if let Some(dir) = cwd {
            let p = std::path::Path::new(dir);
            if !p.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("working directory not found: {}", dir),
                ));
            }
        }
        let term_name = if terminfo_has("vesper") { "vesper" } else { "xterm-256color" };
        let term_c = CString::new(term_name).unwrap();
        let bash = base == "bash";
        let zsh = base == "zsh";
        let fish = base == "fish";
        let dash = base == "dash"
            || (base == "sh"
                && std::fs::canonicalize(&shell)
                    .ok()
                    .and_then(|p| p.file_name().map(|n| n == "dash"))
                    .unwrap_or(false));
        let pwsh = base == "pwsh" || base == "powershell";
        let zdot_dir = if zsh { setup_zsh_integration() } else { None };
        let dash_env = if dash && command.is_none() { setup_dash_integration() } else { None };
        let pwsh_init_c = if pwsh && command.is_none() {
            setup_pwsh_integration().and_then(|path| {
                CString::new(format!(". '{}'", path.replace('\'', "''"))).ok()
            })
        } else {
            None
        };
        let fish_init_c = if fish && command.is_none() {
            CString::new(fish_init_command()).ok()
        } else {
            None
        };

        let mut ws = WinSize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: cols.saturating_mul(cell_w),
            ws_ypixel: rows.saturating_mul(cell_h),
        };
        let mut master: libc::c_int = 0;
        let pid = unsafe {
            libc::forkpty(
                &mut master as *mut _,
                ptr::null_mut(),
                ptr::null(),
                &mut ws as *mut WinSize as *mut libc::winsize,
            )
        };
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            // Child.
            unsafe {
                libc::signal(libc::SIGCHLD, libc::SIG_DFL);
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                let term = CString::new("TERM").unwrap();
                libc::setenv(term.as_ptr(), term_c.as_ptr(), 1);
                let ct = CString::new("COLORTERM").unwrap();
                let ctv = CString::new("truecolor").unwrap();
                libc::setenv(ct.as_ptr(), ctv.as_ptr(), 1);
                let tp = CString::new("TERM_PROGRAM").unwrap();
                let tpv = CString::new("vesper").unwrap();
                libc::setenv(tp.as_ptr(), tpv.as_ptr(), 1);
                let tpv = CString::new("TERM_PROGRAM_VERSION").unwrap();
                let tpvval = CString::new(env!("CARGO_PKG_VERSION")).unwrap();
                libc::setenv(tpv.as_ptr(), tpvval.as_ptr(), 1);
                if bash {
                    let key = CString::new("PROMPT_COMMAND").unwrap();
                    let old = std::env::var("PROMPT_COMMAND").unwrap_or_default();
                    let hook = "printf '\\033]133;D;%s\\007\\033]133;A;cwd=%s;user=%s;host=%s\\007' \"$?\" \"$PWD\" \"${USER:-}\" \"${HOSTNAME:-}\"; \
                        if [[ -z ${_VESPER_OSC133:-} ]]; then \
                          PS1=\"${PS1}\\[\\033]133;B\\007\\]\"; \
                          PS0='\\033]133;C\\007'; \
                          _VESPER_OSC133=1; \
                        fi";
                    let val = if old.is_empty() { hook.to_string() } else { format!("{}; {}", hook, old) };
                    if let Ok(c) = CString::new(val) { libc::setenv(key.as_ptr(), c.as_ptr(), 1); }
                }
                if let Some(dir) = &zdot_dir {
                    let key = CString::new("ZDOTDIR").unwrap();
                    if let Ok(c) = CString::new(dir.as_str()) { libc::setenv(key.as_ptr(), c.as_ptr(), 1); }
                }
                if let Some(path) = &dash_env {
                    let key = CString::new("ENV").unwrap();
                    if let Ok(c) = CString::new(path.as_str()) { libc::setenv(key.as_ptr(), c.as_ptr(), 1); }
                }

                if let Some(c) = &cwd_c {
                    if libc::chdir(c.as_ptr()) != 0 {
                        let msg = b"vesper: cannot chdir to requested working directory; falling back to HOME\n";
                        libc::write(2, msg.as_ptr() as *const _, msg.len());
                        if let Ok(home) = std::env::var("HOME") {
                            if let Ok(h) = CString::new(home) {
                                libc::chdir(h.as_ptr());
                            }
                        }
                    }
                } else if let Ok(home) = std::env::var("HOME") {
                    if let Ok(h) = CString::new(home) {
                        libc::chdir(h.as_ptr());
                    }
                }
                if let Some(cmd) = &cmd_c {
                    let flag = CString::new("-c").unwrap();
                    let args = [base_c.as_ptr(), flag.as_ptr(), cmd.as_ptr(), ptr::null()];
                    libc::execvp(shell_c.as_ptr(), args.as_ptr());
                } else if let Some(init) = &fish_init_c {
                    let flag = CString::new("-C").unwrap();
                    let args = [argv0_c.as_ptr(), flag.as_ptr(), init.as_ptr(), ptr::null()];
                    libc::execvp(shell_c.as_ptr(), args.as_ptr());
                } else if let Some(init) = &pwsh_init_c {
                    let nologo = CString::new("-NoLogo").unwrap();
                    let noexit = CString::new("-NoExit").unwrap();
                    let command_flag = CString::new("-Command").unwrap();
                    let args = [argv0_c.as_ptr(), nologo.as_ptr(), noexit.as_ptr(), command_flag.as_ptr(), init.as_ptr(), ptr::null()];
                    libc::execvp(shell_c.as_ptr(), args.as_ptr());
                } else {
                    let args = [argv0_c.as_ptr(), ptr::null()];
                    libc::execvp(shell_c.as_ptr(), args.as_ptr());
                }
                // exec failed
                let msg = b"vesper: exec shell failed\n";
                libc::write(2, msg.as_ptr() as *const _, msg.len());
                libc::_exit(127);
            }
        }
        // Parent.
        unsafe {
            let flags = libc::fcntl(master, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            let fdflags = libc::fcntl(master, libc::F_GETFD);
            if fdflags >= 0 {
                libc::fcntl(master, libc::F_SETFD, fdflags | libc::FD_CLOEXEC);
            }
        }
        Ok(Pty { master, pid, dead: false, remote: None })
    }

    /// Attach to a persistent daemon session instead of spawning a local PTY.
    pub fn attach(
        name: &str,
        cols: u16,
        rows: u16,
        cell_w: u16,
        cell_h: u16,
        shell_override: Option<&str>,
        cwd: Option<&str>,
        command: Option<&str>,
    ) -> io::Result<Pty> {
        let remote = crate::session::attach(name, cols, rows, cell_w, cell_h, shell_override, cwd, command)?;
        let master = remote.data_fd;
        let pid = remote.pid;
        Ok(Pty { master, pid, dead: false, remote: Some(remote) })
    }

    pub fn resize(&mut self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) {
        if let Some(remote) = &mut self.remote {
            remote.resize(cols, rows, cell_w, cell_h);
            return;
        }
        let ws = WinSize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: cols.saturating_mul(cell_w),
            ws_ypixel: rows.saturating_mul(cell_h),
        };
        unsafe {
            libc::ioctl(self.master, libc::TIOCSWINSZ, &ws as *const WinSize);
        }
    }

    /// Read available bytes. Ok(0) means nothing available (EAGAIN) or EOF; caller checks dead.
    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe { libc::read(self.master, buf.as_mut_ptr() as *mut _, buf.len()) };
        if n >= 0 {
            if n == 0 {
                self.dead = true;
            }
            Ok(n as usize)
        } else {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EAGAIN) | Some(libc::EINTR) => Ok(0),
                Some(libc::EIO) => {
                    self.dead = true;
                    Ok(0)
                }
                _ => {
                    self.dead = true;
                    Err(e)
                }
            }
        }
    }

    /// Write some bytes, returning how many were accepted. EAGAIN -> Ok(0).
    pub fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let n = unsafe { libc::write(self.master, data.as_ptr() as *const _, data.len()) };
        if n >= 0 {
            Ok(n as usize)
        } else {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EAGAIN) | Some(libc::EINTR) => Ok(0),
                Some(libc::EIO) => {
                    self.dead = true;
                    Ok(0)
                }
                _ => {
                    self.dead = true;
                    Err(e)
                }
            }
        }
    }

    pub fn close(&mut self) {
        if self.master >= 0 {
            unsafe {
                libc::close(self.master);
            }
            self.master = -1;
        }
        if let Some(mut r) = self.remote.take() {
            r.data_fd = -1;
            drop(r);
        }
        self.dead = true;
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.close();
    }
}

fn terminfo_has(name: &str) -> bool {
    let mut dirs: Vec<PathBuf> = vec![
        PathBuf::from("/usr/share/terminfo"),
        PathBuf::from("/usr/lib/terminfo"),
        PathBuf::from("/etc/terminfo"),
        PathBuf::from("/usr/local/share/terminfo"),
    ];
    if let Some(h) = std::env::var_os("HOME") {
        dirs.push(PathBuf::from(h).join(".terminfo"));
    }
    if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
        dirs.push(PathBuf::from(x).join("terminfo"));
    }
    if let Some(d) = std::env::var_os("TERMINFO_DIRS") {
        for part in std::env::split_paths(&d) {
            dirs.push(part);
        }
    }
    let prefix = name.chars().next().map(|c| c.to_string()).unwrap_or_default();
    dirs.iter().any(|d| d.join(&prefix).join(name).is_file() || d.join(name).is_file())
}

/// Fish OSC 133 prompt marks and preexec command metadata, injected via `fish -C` at spawn.
const FISH_INIT: &str = "function __vesper_prompt --on-event fish_prompt; \
printf '\\033]133;D;%s\\007\\033]133;A;cwd=%s;user=%s;host=%s\\007' $status \"$PWD\" \"$USER\" \"$hostname\"; end; \
function __vesper_preexec --on-event fish_preexec; \
printf '\\033]133;B\\007\\033]133;C;cmdline=%s\\007' \"$argv\"; end";

fn fish_init_command() -> &'static str {
    FISH_INIT
}

fn setup_zsh_integration() -> Option<String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!("vesper-zdot-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).ok()?;
    let orig = std::env::var("ZDOTDIR").ok().filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOME").ok().map(|h| format!("{}/.zshrc", h.trim_end_matches('/'))))
        .unwrap_or_else(|| "/dev/null".into());
    let mut rc = String::from("if [[ -f ");
    rc.push_str(&crate::util::shell_quote(&orig));
    rc.push_str(" ]]; then source ");
    rc.push_str(&crate::util::shell_quote(&orig));
    rc.push_str("; fi\n");
    rc.push_str("__vesper_prompt() { local s=$?; printf '\\033]133;D;%s\\007\\033]133;A;cwd=%s;user=%s;host=%s\\007' \"$s\" \"$PWD\" \"$USER\" \"$HOST\"; }\n");
    rc.push_str("__vesper_preexec() { printf '\\033]133;C;cmdline=%s\\007' \"$1\"; }\n");
    rc.push_str("precmd_functions+=(__vesper_prompt)\n");
    rc.push_str("preexec_functions+=(__vesper_preexec)\n");
    rc.push_str("PROMPT=\"${PROMPT}%{$'\\033]133;B\\007'%}\"\n");
    std::fs::write(dir.join(".zshrc"), rc).ok()?;
    Some(dir.to_string_lossy().into_owned())
}

fn unique_temp_dir(prefix: &str) -> Option<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!("{}-{}-{}", prefix, std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn setup_dash_integration() -> Option<String> {
    let dir = unique_temp_dir("vesper-dash")?;
    let mut rc = String::new();
    if let Ok(orig) = std::env::var("ENV") {
        if !orig.is_empty() && std::path::Path::new(&orig).is_file() {
            rc.push_str("if [ -f ");
            rc.push_str(&crate::util::shell_quote(&orig));
            rc.push_str(" ]; then . ");
            rc.push_str(&crate::util::shell_quote(&orig));
            rc.push_str("; fi\n");
        }
    }
    rc.push_str("__vesper_prompt() { printf '\\033]133;D;%s\\007\\033]133;A;cwd=%s;user=%s;host=%s\\007' \"$1\" \"$PWD\" \"${USER:-}\" \"${HOSTNAME:-}\"; }\n");
    rc.push_str("PS1='$(__vesper_prompt $?)'\"${PS1}\"'$(printf \"\\033]133;B\\007\")'\n");
    let path = dir.join("env");
    std::fs::write(&path, rc).ok()?;
    Some(path.to_string_lossy().into_owned())
}

fn setup_pwsh_integration() -> Option<String> {
    let dir = unique_temp_dir("vesper-pwsh")?;
    let script = r#"$__vesper_e = [char]27
$__vesper_b = [char]7
function global:prompt {
  $code = 0
  if ($LASTEXITCODE -is [int] -and $LASTEXITCODE -ne 0) { $code = $LASTEXITCODE }
  elseif (-not $?) { $code = 1 }
  $cmd = ''
  $h = Get-History -ErrorAction SilentlyContinue | Select-Object -Last 1
  if ($h) { $cmd = $h.CommandLine }
  $cwd = $PWD.Path
  $user = $env:USER
  $hostn = $env:COMPUTERNAME
  if (-not $hostn) { $hostn = $env:HOSTNAME }
  $osc = $__vesper_e + ']133;D;' + $code + ';cmdline=' + $cmd + $__vesper_b + $__vesper_e + ']133;A;cwd=' + $cwd + ';user=' + $user + ';host=' + $hostn + $__vesper_b + $__vesper_e + ']133;B' + $__vesper_b
  [Console]::Out.Write($osc)
  "PS $cwd> "
}
"#;
    let path = dir.join("init.ps1");
    std::fs::write(&path, script).ok()?;
    Some(path.to_string_lossy().into_owned())
}

fn shell_command(override_shell: Option<&str>) -> (String, String) {
    let shell = override_shell
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "/bin/sh".into());
    let base = shell.rsplit('/').next().unwrap_or("sh").to_string();
    (shell, format!("-{}", base))
}

static EXIT_STATUSES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<i32, i32>>> =
    std::sync::OnceLock::new();
static PANE_PIDS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<i32>>> =
    std::sync::OnceLock::new();

fn exit_statuses() -> &'static std::sync::Mutex<std::collections::HashMap<i32, i32>> {
    EXIT_STATUSES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn pane_pids() -> &'static std::sync::Mutex<std::collections::HashSet<i32>> {
    PANE_PIDS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

pub fn register_pane(pid: i32) {
    if let Ok(mut pids) = pane_pids().lock() {
        pids.insert(pid);
    }
}

pub fn unregister_pane(pid: i32) {
    if let Ok(mut pids) = pane_pids().lock() {
        pids.remove(&pid);
    }
    if let Ok(mut statuses) = exit_statuses().lock() {
        statuses.remove(&pid);
    }
}

pub fn exit_code_from_status(status: i32) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

pub fn take_exit_status(pid: i32) -> Option<i32> {
    exit_statuses().lock().ok().and_then(|mut m| m.remove(&pid))
}

pub fn reap_children() -> Vec<(i32, i32)> {
    let mut exited = Vec::new();
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status as *mut _, libc::WNOHANG) };
        if pid > 0 {
            let tracked = pane_pids().lock().map(|pids| pids.contains(&pid)).unwrap_or(false);
            if tracked {
                if let Ok(mut m) = exit_statuses().lock() {
                    m.insert(pid, status);
                }
                exited.push((pid, status));
            }
        } else {
            break;
        }
    }
    exited
}

pub fn install_sigchld() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = sigchld_handler as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0; // no SA_RESTART: interrupt poll() on child exit
        libc::sigaction(libc::SIGCHLD, &sa, ptr::null_mut());
        let mut ea: libc::sigaction = std::mem::zeroed();
        ea.sa_sigaction = exit_handler as *const () as usize;
        libc::sigemptyset(&mut ea.sa_mask);
        ea.sa_flags = 0;
        libc::sigaction(libc::SIGTERM, &ea, ptr::null_mut());
        libc::sigaction(libc::SIGHUP, &ea, ptr::null_mut());
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

static EXIT_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn exit_requested() -> bool {
    EXIT_REQUESTED.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
pub fn clear_exit_requested() {
    EXIT_REQUESTED.store(false, std::sync::atomic::Ordering::Relaxed);
}

extern "C" fn sigchld_handler(_sig: libc::c_int) {}
extern "C" fn exit_handler(_sig: libc::c_int) {
    EXIT_REQUESTED.store(true, std::sync::atomic::Ordering::Relaxed);
}

impl Pty {
    /// Hang up the shell/process group and close the master on app shutdown.
    pub fn terminate(&mut self) {
        if self.remote.is_some() {
            self.close();
            return;
        }
        if self.pid > 0 {
            unsafe {
                libc::kill(-self.pid, libc::SIGHUP);
                libc::kill(self.pid, libc::SIGHUP);
            }
        }
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn fish_init_emits_osc133_prompt_marks() {
        let init = fish_init_command();
        assert!(init.contains("fish_prompt"));
        assert!(init.contains("133;D"));
        assert!(init.contains("133;A"));
        assert!(init.contains("fish_preexec"));
        assert!(init.contains("133;B"));
        assert!(init.contains("133;C;cmdline="));
        assert!(init.contains("133;A;cwd="));
        assert!(init.contains("user=%s;host=%s"));
    }

    #[test]
    fn dash_and_pwsh_integrations_emit_osc133_context() {
        let dash = setup_dash_integration().expect("dash env");
        let rc = std::fs::read_to_string(&dash).unwrap();
        assert!(rc.contains("133;D;%s"));
        assert!(rc.contains("133;A;cwd=%s;user=%s;host=%s"));
        assert!(rc.contains("133;B"));
        if let Ok(status) = std::process::Command::new("dash").arg("-n").arg(&dash).status() {
            assert!(status.success(), "dash ENV hook syntax");
        }
        let _ = std::fs::remove_file(&dash);
        let pwsh = setup_pwsh_integration().expect("pwsh init");
        let script = std::fs::read_to_string(&pwsh).unwrap();
        assert!(script.contains("function global:prompt"));
        assert!(script.contains("133;D;"));
        assert!(script.contains("133;A;cwd="));
        assert!(script.contains("133;B"));
        let _ = std::fs::remove_dir_all(std::path::Path::new(&pwsh).parent().unwrap());
    }

    #[test]
    fn zsh_integration_emits_osc133_prompt_metadata() {
        let dir = setup_zsh_integration().expect("zdot dir");
        let rc = std::fs::read_to_string(format!("{}/.zshrc", dir)).unwrap();
        assert!(rc.contains("133;D"));
        assert!(rc.contains("133;A"));
        assert!(rc.contains("133;B"));
        assert!(rc.contains("133;C;cmdline="));
        assert!(rc.contains("133;A;cwd=%s;user=%s;host=%s"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pty_spawn_command_and_eof() {
        let mut p = Pty::spawn(20, 5, 8, 16, Some("/bin/sh"), None, Some("printf hello")).unwrap();
        let pid = p.pid;
        let mut out = Vec::new();
        let mut buf = [0u8; 128];
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match p.read(&mut buf) {
                Ok(n) if n > 0 => out.extend_from_slice(&buf[..n]),
                Ok(_) => {
                    if p.dead { break; }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        assert!(String::from_utf8_lossy(&out).contains("hello"));
        p.close();
        let mut status = 0;
        unsafe {
            libc::waitpid(pid, &mut status, 0);
        }
    }

    #[test]
    fn reaped_child_output_still_drains() {
        let mut p = Pty::spawn(20, 5, 8, 16, Some("/bin/sh"), None, Some("printf reaped-ok")).unwrap();
        let pid = p.pid;
        let mut status = 0;
        unsafe {
            libc::waitpid(pid, &mut status, 0);
        }
        let mut out = Vec::new();
        let mut buf = [0u8; 128];
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match p.read(&mut buf) {
                Ok(n) if n > 0 => out.extend_from_slice(&buf[..n]),
                Ok(_) => {
                    if p.dead {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        assert!(String::from_utf8_lossy(&out).contains("reaped-ok"));
        p.close();
    }

    #[test]
    fn pty_io_errors_set_dead_and_surface_error() {
        let mut p = Pty { master: -1, pid: 0, dead: false, remote: None };
        assert!(p.write(b"x").is_err());
        assert!(p.dead);
        let mut p = Pty { master: -1, pid: 0, dead: false, remote: None };
        let mut buf = [0u8; 4];
        assert!(p.read(&mut buf).is_err());
        assert!(p.dead);
        p.close();
    }

    #[test]
    fn signal_install_sets_exit_flag() {
        clear_exit_requested();
        install_sigchld();
        assert!(!exit_requested());
        unsafe {
            libc::raise(libc::SIGTERM);
        }
        assert!(exit_requested());
        clear_exit_requested();
    }
}
