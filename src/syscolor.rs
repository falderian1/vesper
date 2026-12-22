//! Follow the desktop color scheme via the XDG Desktop Portal Settings API.
//! Minimal D-Bus client over the session bus socket; no extra dependencies.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ColorScheme {
    Dark,
    Light,
}

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;
const MSG_SIGNAL: u8 = 4;

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_IFACE: &str = "org.freedesktop.portal.Settings";

pub struct Portal {
    stream: UnixStream,
    buf: Vec<u8>,
    serial: u32,
    query_serial: u32,
    pending: Option<ColorScheme>,
    closed: bool,
}

impl Portal {
    /// Connect to the session bus, subscribe to color-scheme changes, and query
    /// the current scheme. Returns immediately after a short wait; a late query
    /// reply is picked up later through `poll`.
    pub fn connect() -> io::Result<(Portal, Option<ColorScheme>)> {
        let mut p = open_bus()?;
        // Ask the bus daemon to deliver SettingChanged signals.
        let rule = "type='signal',sender='org.freedesktop.portal.Desktop',\
                    interface='org.freedesktop.portal.Settings',\
                    member='SettingChanged',path='/org/freedesktop/portal/desktop'";
        let mut body = Vec::new();
        put_str(&mut body, rule);
        let match_serial = p.next_serial();
        let m = build_call(
            match_serial,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "AddMatch",
            "s",
            &body,
        );
        p.send(&m)?;

        let mut body = Vec::new();
        put_str(&mut body, "org.freedesktop.appearance");
        put_str(&mut body, "color-scheme");
        let query_serial = p.next_serial();
        let m = build_call(
            query_serial,
            PORTAL_DEST,
            PORTAL_PATH,
            PORTAL_IFACE,
            "Read",
            "ss",
            &body,
        );
        p.send(&m)?;
        p.query_serial = query_serial;
        p.wait_reply(query_serial, Duration::from_millis(250));
        let initial = p.pending.take();
        Ok((p, initial))
    }

    pub fn fd(&self) -> RawFd {
        self.stream.as_raw_fd()
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Drain available D-Bus traffic and return the latest color scheme if changed.
    pub fn poll(&mut self) -> Option<ColorScheme> {
        if self.closed {
            return None;
        }
        self.drain();
        if !self.closed && self.fill().is_err() {
            self.closed = true;
        }
        self.drain();
        self.pending.take()
    }

    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1);
        if self.serial == 0 {
            self.serial = 1;
        }
        self.serial
    }

    fn send(&mut self, data: &[u8]) -> io::Result<()> {
        let mut rest = data;
        let deadline = Instant::now() + Duration::from_millis(300);
        while !rest.is_empty() {
            match self.stream.write(rest) {
                Ok(n) => rest = &rest[n..],
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "dbus write timeout"));
                    }
                    let wait = (deadline - now).min(Duration::from_millis(50));
                    let _ = poll_fd(self.fd(), libc::POLLOUT, wait);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn fill(&mut self) -> io::Result<()> {
        let mut tmp = [0u8; 4096];
        loop {
            match self.stream.read(&mut tmp) {
                Ok(0) => {
                    self.closed = true;
                    return Ok(());
                }
                Ok(n) => self.buf.extend_from_slice(&tmp[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    fn drain(&mut self) {
        loop {
            match parse_message(&self.buf) {
                Ok(None) => break,
                Ok(Some((msg, used))) => {
                    self.buf.drain(..used);
                    self.handle(&msg);
                }
                Err(()) => {
                    self.closed = true;
                    self.buf.clear();
                    break;
                }
            }
        }
    }

    fn handle(&mut self, msg: &Msg) {
        match msg.mtype {
            MSG_METHOD_RETURN if msg.reply_serial == Some(self.query_serial) => {
                if let Some(v) = parse_read_value(msg) {
                    self.pending = Some(v);
                }
            }
            MSG_SIGNAL
                if msg.interface.as_deref() == Some(PORTAL_IFACE)
                    && msg.member.as_deref() == Some("SettingChanged") =>
            {
                if let Some(v) = parse_setting_changed(&msg.body, &msg.signature) {
                    self.pending = Some(v);
                }
            }
            _ => {}
        }
    }

    fn wait_reply(&mut self, serial: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            loop {
                match parse_message(&self.buf) {
                    Ok(None) => break,
                    Ok(Some((msg, used))) => {
                        self.buf.drain(..used);
                        let got = msg.reply_serial == Some(serial)
                            && (msg.mtype == MSG_METHOD_RETURN || msg.mtype == MSG_ERROR);
                        self.handle(&msg);
                        if got {
                            return true;
                        }
                    }
                    Err(()) => {
                        self.closed = true;
                        return false;
                    }
                }
            }
            if self.closed {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let wait = (deadline - now).min(Duration::from_millis(50));
            if poll_fd(self.fd(), libc::POLLIN, wait) {
                if self.fill().is_err() {
                    self.closed = true;
                    return false;
                }
            }
        }
    }
}

fn poll_fd(fd: RawFd, events: i16, timeout: Duration) -> bool {
    let mut pfd = libc::pollfd { fd, events, revents: 0 };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let n = unsafe { libc::poll(&mut pfd, 1, ms) };
    n > 0 && (pfd.revents & (events | libc::POLLHUP | libc::POLLERR)) != 0
}

fn open_bus() -> io::Result<Portal> {
    let path = bus_path();
    let mut s = UnixStream::connect(path)?;
    s.set_read_timeout(Some(Duration::from_millis(400)))?;
    s.set_write_timeout(Some(Duration::from_millis(400)))?;
    // SASL EXTERNAL: hex-encoded decimal uid.
    let uid = unsafe { libc::geteuid() }.to_string();
    let mut ident = String::new();
    for b in uid.bytes() {
        let _ = write!(ident, "{:02x}", b);
    }
    s.write_all(b"\0AUTH EXTERNAL ")?;
    s.write_all(ident.as_bytes())?;
    s.write_all(b"\r\n")?;
    let mut line = Vec::with_capacity(64);
    let mut b = [0u8; 1];
    loop {
        match s.read(&mut b) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "dbus auth eof")),
            Ok(_) => {
                line.push(b[0]);
                if line.len() > 4096 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "dbus auth line too long"));
                }
                if line.ends_with(b"\r\n") {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if !line.starts_with(b"OK ") {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "dbus auth rejected"));
    }
    s.write_all(b"BEGIN\r\n")?;
    s.set_nonblocking(true)?;
    let mut p = Portal {
        stream: s,
        buf: Vec::new(),
        serial: 0,
        query_serial: 0,
        pending: None,
        closed: false,
    };
    let hello_serial = p.next_serial();
    let m = build_call(
        hello_serial,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
        "Hello",
        "",
        &[],
    );
    p.send(&m)?;
    if !p.wait_reply(hello_serial, Duration::from_millis(400)) {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "dbus hello timeout"));
    }
    Ok(p)
}

fn bus_path() -> PathBuf {
    if let Some(addr) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") {
        if let Some(addr) = addr.to_str() {
            for part in addr.split(';') {
                let Some(rest) = part.strip_prefix("unix:") else { continue };
                for kv in rest.split(',') {
                    if let Some(p) = kv.strip_prefix("path=") {
                        return PathBuf::from(percent_decode(p));
                    }
                }
            }
        }
    }
    if let Some(x) = std::env::var_os("XDG_RUNTIME_DIR") {
        if !x.is_empty() {
            return PathBuf::from(x).join("bus");
        }
    }
    PathBuf::from(format!("/run/user/{}/bus", unsafe { libc::geteuid() }))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ---- Minimal D-Bus wire format (little-endian only) ----

#[inline]
fn align_up(n: usize, a: usize) -> usize {
    (n + a - 1) & !(a - 1)
}

fn pad(v: &mut Vec<u8>, a: usize) {
    let n = align_up(v.len(), a);
    v.resize(n, 0);
}

fn put_u32(v: &mut Vec<u8>, x: u32) {
    pad(v, 4);
    v.extend_from_slice(&x.to_le_bytes());
}

fn put_str(v: &mut Vec<u8>, s: &str) {
    put_u32(v, s.len() as u32);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
}

fn put_sig(v: &mut Vec<u8>, s: &str) {
    v.push(s.len() as u8);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
}

fn put_field(v: &mut Vec<u8>, code: u8, sig: &str, val: &str) {
    pad(v, 8);
    v.push(code);
    put_sig(v, sig);
    match sig {
        "s" | "o" => put_str(v, val),
        "g" => put_sig(v, val),
        _ => {}
    }
}

#[cfg(test)]
fn put_field_u32(v: &mut Vec<u8>, code: u8, val: u32) {
    pad(v, 8);
    v.push(code);
    put_sig(v, "u");
    put_u32(v, val);
}

fn build_call(serial: u32, dest: &str, path: &str, iface: &str, member: &str, sig: &str, body: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; 16];
    v[0] = b'l';
    v[1] = MSG_METHOD_CALL;
    v[2] = 0;
    // Flags must be 0: callers await replies for Hello/AddMatch/Read.
    v[3] = 0;
    put_field(&mut v, 1, "o", path);
    put_field(&mut v, 2, "s", iface);
    put_field(&mut v, 3, "s", member);
    put_field(&mut v, 6, "s", dest);
    if !sig.is_empty() {
        put_field(&mut v, 8, "g", sig);
    }
    let fields_len = (v.len() - 16) as u32;
    pad(&mut v, 8);
    v[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
    v[8..12].copy_from_slice(&serial.to_le_bytes());
    v[12..16].copy_from_slice(&fields_len.to_le_bytes());
    v.extend_from_slice(body);
    v
}

struct Reader<'a> {
    d: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(d: &'a [u8]) -> Self {
        Reader { d, pos: 0 }
    }
    fn align(&mut self, a: usize) {
        self.pos = align_up(self.pos, a);
    }
    fn u32(&mut self) -> Option<u32> {
        self.align(4);
        let end = self.pos.checked_add(4)?;
        let b = self.d.get(self.pos..end)?;
        self.pos = end;
        Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn string(&mut self) -> Option<String> {
        self.align(4);
        let len = self.u32()? as usize;
        let end = self.pos.checked_add(len)?;
        let b = self.d.get(self.pos..end)?;
        if *self.d.get(end)? != 0 {
            return None;
        }
        self.pos = end + 1;
        Some(String::from_utf8_lossy(b).into_owned())
    }
    fn signature(&mut self) -> Option<String> {
        let len = *self.d.get(self.pos)? as usize;
        self.pos += 1;
        let end = self.pos.checked_add(len)?;
        let b = self.d.get(self.pos..end)?;
        if *self.d.get(end)? != 0 {
            return None;
        }
        self.pos = end + 1;
        Some(String::from_utf8_lossy(b).into_owned())
    }
    fn variant_u32(&mut self) -> Option<u32> {
        for _ in 0..8 {
            let sig = self.signature()?;
            match sig.as_str() {
                "v" => continue,
                "u" => return self.u32(),
                "i" => return self.u32(),
                _ => return None,
            }
        }
        None
    }
}

struct Msg {
    mtype: u8,
    reply_serial: Option<u32>,
    interface: Option<String>,
    member: Option<String>,
    signature: String,
    body: Vec<u8>,
}

fn parse_message(d: &[u8]) -> Result<Option<(Msg, usize)>, ()> {
    if d.len() < 16 {
        return Ok(None);
    }
    if d[0] != b'l' {
        return Err(());
    }
    let mtype = d[1];
    let body_len = u32::from_le_bytes([d[4], d[5], d[6], d[7]]) as usize;
    let fields_len = u32::from_le_bytes([d[12], d[13], d[14], d[15]]) as usize;
    if fields_len > 65536 || body_len > 1 << 20 {
        return Err(());
    }
    let body_off = align_up(16usize.checked_add(fields_len).ok_or(())?, 8);
    let total = body_off.checked_add(body_len).ok_or(())?;
    if d.len() < total {
        return Ok(None);
    }
    let mut pos = 16usize;
    let fields_end = 16 + fields_len;
    let mut reply_serial = None;
    let mut interface = None;
    let mut member = None;
    let mut signature = String::new();
    while pos < fields_end {
        pos = align_up(pos, 8);
        if pos >= fields_end {
            break;
        }
        let code = *d.get(pos).ok_or(())?;
        pos += 1;
        let sig = read_signature_at(d, &mut pos).ok_or(())?;
        match code {
            1 | 6 | 7 => {
                if sig != "s" && sig != "o" {
                    return Err(());
                }
                let _ = read_str_at(d, &mut pos).ok_or(())?;
            }
            2 => {
                if sig != "s" {
                    return Err(());
                }
                interface = Some(read_str_at(d, &mut pos).ok_or(())?);
            }
            3 => {
                if sig != "s" {
                    return Err(());
                }
                member = Some(read_str_at(d, &mut pos).ok_or(())?);
            }
            4 => {
                if sig != "s" {
                    return Err(());
                }
                let _ = read_str_at(d, &mut pos).ok_or(())?;
            }
            5 => {
                if sig != "u" {
                    return Err(());
                }
                pos = align_up(pos, 4);
                let b = d.get(pos..pos + 4).ok_or(())?;
                reply_serial = Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
                pos += 4;
            }
            8 => {
                if sig != "g" {
                    return Err(());
                }
                signature = read_signature_at(d, &mut pos).ok_or(())?;
            }
            9 => {
                if sig != "u" {
                    return Err(());
                }
                pos = align_up(pos, 4);
                let _ = d.get(pos..pos + 4).ok_or(())?;
                pos += 4;
            }
            _ => return Err(()),
        }
    }
    let msg = Msg {
        mtype,
        reply_serial,
        interface,
        member,
        signature,
        body: d[body_off..total].to_vec(),
    };
    Ok(Some((msg, total)))
}

fn read_u32_at(d: &[u8], pos: &mut usize) -> Option<u32> {
    *pos = align_up(*pos, 4);
    let b = d.get(*pos..*pos + 4)?;
    *pos += 4;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_str_at(d: &[u8], pos: &mut usize) -> Option<String> {
    *pos = align_up(*pos, 4);
    let len = read_u32_at(d, pos)? as usize;
    let end = (*pos).checked_add(len)?;
    let b = d.get(*pos..end)?;
    if *d.get(end)? != 0 {
        return None;
    }
    *pos = end + 1;
    Some(String::from_utf8_lossy(b).into_owned())
}

fn read_signature_at(d: &[u8], pos: &mut usize) -> Option<String> {
    let len = *d.get(*pos)? as usize;
    *pos += 1;
    let end = (*pos).checked_add(len)?;
    let b = d.get(*pos..end)?;
    if *d.get(end)? != 0 {
        return None;
    }
    *pos = end + 1;
    Some(String::from_utf8_lossy(b).into_owned())
}

fn scheme_from_u32(v: u32) -> Option<ColorScheme> {
    match v {
        1 => Some(ColorScheme::Dark),
        2 => Some(ColorScheme::Light),
        _ => None,
    }
}

fn parse_read_value(msg: &Msg) -> Option<ColorScheme> {
    if msg.signature != "v" {
        return None;
    }
    let mut r = Reader::new(&msg.body);
    scheme_from_u32(r.variant_u32()?)
}

fn parse_setting_changed(body: &[u8], signature: &str) -> Option<ColorScheme> {
    if signature != "ssv" {
        return None;
    }
    let mut r = Reader::new(body);
    let ns = r.string()?;
    let key = r.string()?;
    if ns != "org.freedesktop.appearance" || key != "color-scheme" {
        return None;
    }
    scheme_from_u32(r.variant_u32()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(serial: u32, reply_serial: u32, sig: &str, body: &[u8]) -> Vec<u8> {
        let mut v = vec![0u8; 16];
        v[0] = b'l';
        v[1] = MSG_METHOD_RETURN;
        v[2] = 0;
        v[3] = 1;
        put_field_u32(&mut v, 5, reply_serial);
        if !sig.is_empty() {
            put_field(&mut v, 8, "g", sig);
        }
        let fields_len = (v.len() - 16) as u32;
        pad(&mut v, 8);
        v[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
        v[8..12].copy_from_slice(&serial.to_le_bytes());
        v[12..16].copy_from_slice(&fields_len.to_le_bytes());
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn decodes_nested_variant_reply() {
        let body = [1, b'v', 0, 1, b'u', 0, 0, 0, 2, 0, 0, 0];
        let raw = reply(9, 3, "v", &body);
        let (msg, used) = parse_message(&raw).unwrap().unwrap();
        assert_eq!(used, raw.len());
        assert_eq!(msg.reply_serial, Some(3));
        assert_eq!(parse_read_value(&msg), Some(ColorScheme::Light));
    }

    #[test]
    fn decodes_single_variant_reply() {
        let body = [1, b'u', 0, 0, 1, 0, 0, 0];
        let raw = reply(10, 3, "v", &body);
        let (msg, _) = parse_message(&raw).unwrap().unwrap();
        assert_eq!(parse_read_value(&msg), Some(ColorScheme::Dark));
    }

    #[test]
    fn parses_setting_changed() {
        let mut body = Vec::new();
        put_str(&mut body, "org.freedesktop.appearance");
        put_str(&mut body, "color-scheme");
        put_sig(&mut body, "u");
        put_u32(&mut body, 2);
        assert_eq!(parse_setting_changed(&body, "ssv"), Some(ColorScheme::Light));
    }

    #[test]
    fn incomplete_message_waits() {
        let raw = reply(1, 1, "v", &[1, b'u', 0, 0, 1, 0, 0, 0]);
        for n in 0..raw.len() {
            assert!(parse_message(&raw[..n]).unwrap().is_none());
        }
        assert!(parse_message(&raw).unwrap().is_some());
    }

    #[test]
    fn decodes_bus_method_return() {
        // Hello reply shape (signature s) is enough to exercise header fields.
        let mut body = Vec::new();
        put_str(&mut body, ":1.42");
        let raw = reply(1, 1, "s", &body);
        let (msg, _) = parse_message(&raw).unwrap().unwrap();
        assert_eq!(msg.reply_serial, Some(1));
        assert_eq!(msg.signature, "s");
    }

    #[test]
    fn method_calls_expect_replies() {
        for (member, sig) in [("Hello", ""), ("AddMatch", "s"), ("Read", "ss")] {
            let m = build_call(7, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", member, sig, &[]);
            assert_eq!(&m[..4], b"l\x01\x00\x00", "{} flags must be 0", member);
        }
    }
}
