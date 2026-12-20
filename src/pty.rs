//! PTY spawn, non-blocking I/O, resize, child reaping. libc only.

use std::ffi::CString;
use std::io;
use std::os::unix::io::RawFd;
use std::ptr;

pub struct Pty {
    pub master: RawFd,
    pub pid: i32,
    pub dead: bool,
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
    pub fn spawn(cols: u16, rows: u16, cell_w: u16, cell_h: u16, shell_override: Option<&str>) -> io::Result<Pty> {
        let (shell, argv0) = shell_command(shell_override);
        let shell_c = CString::new(shell.as_str()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "shell path"))?;
        let argv0_c = CString::new(argv0.as_str()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "argv0"))?;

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
                let termv = CString::new("xterm-256color").unwrap();
                libc::setenv(term.as_ptr(), termv.as_ptr(), 1);
                let ct = CString::new("COLORTERM").unwrap();
                let ctv = CString::new("truecolor").unwrap();
                libc::setenv(ct.as_ptr(), ctv.as_ptr(), 1);
                let tp = CString::new("TERM_PROGRAM").unwrap();
                let tpv = CString::new("wisp").unwrap();
                libc::setenv(tp.as_ptr(), tpv.as_ptr(), 1);

                if let Ok(home) = std::env::var("HOME") {
                    if let Ok(h) = CString::new(home) {
                        libc::chdir(h.as_ptr());
                    }
                }
                let args = [argv0_c.as_ptr(), ptr::null()];
                libc::execvp(shell_c.as_ptr(), args.as_ptr());
                // exec failed
                libc::write(2, b"wisp: exec shell failed\n".as_ptr() as *const _, 25);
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
        Ok(Pty { master, pid, dead: false })
    }

    pub fn resize(&self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) {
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
            Ok(n as usize)
        } else {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EAGAIN) | Some(libc::EINTR) => Ok(0),
                Some(libc::EIO) => {
                    self.dead = true;
                    Ok(0)
                }
                _ => Err(e),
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
                _ => Err(e),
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
        self.dead = true;
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        self.close();
    }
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

pub fn reap_children() -> Vec<i32> {
    let mut exited = Vec::new();
    loop {
        let mut status = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status as *mut _, libc::WNOHANG) };
        if pid > 0 {
            exited.push(pid);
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
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

extern "C" fn sigchld_handler(_sig: libc::c_int) {}
