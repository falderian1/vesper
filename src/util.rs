//! Pure utility helpers shared by the Wayland frontend.

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hv = |c: u8| match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' => Some(c - b'a' + 10),
                b'A'..=b'F' => Some(c - b'A' + 10),
                _ => None,
            };
            if let (Some(h), Some(l)) = (hv(b[i + 1]), hv(b[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn uri_to_path(line: &str) -> Option<String> {
    let rest = line.strip_prefix("file://")?;
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    Some(percent_decode(&rest[slash..]))
}

pub(crate) fn proc_cwd(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    std::fs::read_link(format!("/proc/{}/cwd", pid)).ok().and_then(|p| p.to_str().map(|s| s.to_string()))
}

pub(crate) fn proc_comm(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let s = std::fs::read_to_string(format!("/proc/{}/comm", pid)).ok()?;
    let s = s.trim();
    if s.is_empty() { None } else { Some(s.to_string()) }
}

/// Foreground process-group leader's comm for a PTY master fd, when it is not
/// the shell itself (`shell_pid`). Used for tab titles.
pub(crate) fn fg_proc_name(master: i32, shell_pid: i32) -> Option<String> {
    if master < 0 {
        return None;
    }
    let pg = unsafe { libc::tcgetpgrp(master) };
    if pg <= 0 || pg == shell_pid {
        return None;
    }
    proc_comm(pg)
}

/// Split a command line like a POSIX shell would for simple quoted arguments.
pub(crate) fn split_command_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for c in s.chars() {
        if escaped {
            cur.push(c);
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    escaped = true;
                } else {
                    cur.push(c);
                }
            }
            None => {
                if c == '\\' {
                    escaped = true;
                } else if c == '\'' || c == '"' {
                    quote = Some(c);
                } else if c.is_whitespace() {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                } else {
                    cur.push(c);
                }
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub(crate) fn shell_quote(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:+@%=".contains(c)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub(crate) fn editor_available() -> bool {
    std::env::var("VISUAL").ok().filter(|s| !s.is_empty()).or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.is_empty())).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_handles_escapes_and_invalid_input() {
        assert_eq!(percent_decode("/tmp/a%20b.txt"), "/tmp/a b.txt");
        assert_eq!(percent_decode("%D0%90%41"), "АA");
        assert_eq!(percent_decode("plain/path"), "plain/path");
        assert_eq!(percent_decode("bad%2"), "bad%2");
        assert_eq!(percent_decode("bad%ZZ"), "bad%ZZ");
        assert_eq!(percent_decode("%"), "%");
    }

    #[test]
    fn uri_to_path_accepts_local_hosts_only() {
        assert_eq!(uri_to_path("file:///tmp/a%20b.txt").as_deref(), Some("/tmp/a b.txt"));
        assert_eq!(uri_to_path("file://localhost/tmp/x").as_deref(), Some("/tmp/x"));
        assert_eq!(uri_to_path("file://LOCALHOST/tmp/x").as_deref(), Some("/tmp/x"));
        assert_eq!(uri_to_path("file://remote.example/tmp/x"), None);
        assert_eq!(uri_to_path("https://example.com/x"), None);
        assert_eq!(uri_to_path("file:///"), Some("/".to_string()));
    }

    #[test]
    fn proc_cwd_resolves_self_and_rejects_invalid_pid() {
        assert_eq!(proc_cwd(0), None);
        assert_eq!(proc_cwd(-1), None);
        let cwd = proc_cwd(std::process::id() as i32).expect("self cwd");
        assert!(!cwd.is_empty());
        assert_eq!(std::path::Path::new(&cwd), std::env::current_dir().unwrap().as_path());
    }

    #[test]
    fn proc_comm_reads_self() {
        assert_eq!(proc_comm(0), None);
        let me = proc_comm(std::process::id() as i32).expect("self comm");
        assert!(!me.is_empty());
        assert_eq!(fg_proc_name(-1, 1), None);
    }

    #[test]
    fn shell_quote_and_arg_split() {
        assert_eq!(shell_quote("/tmp/plain.rs:1"), "/tmp/plain.rs:1");
        assert_eq!(shell_quote("/tmp/a b'c"), "'/tmp/a b'\\''c'");
        assert!(shell_quote("").is_empty() || shell_quote("") == "''");
        assert_eq!(split_command_args(r#"code --wait "a b.txt" 'c d'"#), vec!["code", "--wait", "a b.txt", "c d"]);
    }
}

