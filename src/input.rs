//! Keyboard translation: xkbcommon keymap -> key events -> PTY byte sequences.

use std::os::fd::OwnedFd;
use xkbcommon::xkb::keysyms::*;
use xkbcommon::xkb::{
    self, Context, KeyDirection, Keymap, STATE_MODS_EFFECTIVE, State,
};
use std::os::fd::AsRawFd;

pub struct Keyboard {
    ctx: Context,
    state: Option<State>,
    pub rate: i32,
    pub delay: i32,
}

#[derive(Clone, Debug, Default)]
pub struct KeyEvent {
    pub keysym: u32,
    pub utf8: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

#[derive(Clone, Copy)]
pub struct KeyModes {
    pub app_cursor: bool,
    pub newline_mode: bool,
}

impl Keyboard {
    pub fn new() -> Keyboard {
        Keyboard {
            ctx: Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES),
            state: None,
            rate: 25,
            delay: 600,
        }
    }

    pub fn set_keymap(&mut self, fd: OwnedFd, format: u32) {
        // 1 = XKB_V1
        if format != 1 {
            return;
        }
        let size = unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd.as_raw_fd(), &mut st) != 0 {
                return;
            }
            st.st_size as usize
        };
        if size < 2 {
            return;
        }
        let keymap = unsafe {
            Keymap::new_from_fd(&self.ctx, fd, size, xkb::KEYMAP_FORMAT_TEXT_V1, xkb::KEYMAP_COMPILE_NO_FLAGS)
        };
        if let Ok(Some(km)) = keymap {
            self.state = Some(State::new(&km));
        }
    }

    pub fn update_mods(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        if let Some(st) = self.state.as_mut() {
            st.update_mask(depressed, latched, locked, 0, 0, group);
        }
    }

    pub fn mod_active(&self, name: &str) -> bool {
        self.state
            .as_ref()
            .map(|s| s.mod_name_is_active(name, STATE_MODS_EFFECTIVE))
            .unwrap_or(false)
    }

    /// Handle an evdev keycode (already +8 adjusted here). Returns the key event and press state.
    pub fn key_event(&mut self, evdev_key: u32, pressed: bool) -> KeyEvent {
        let keycode = xkb::Keycode::new(evdev_key + 8);
        let Some(state) = self.state.as_mut() else { return KeyEvent::default() };
        let ks = state.key_get_one_sym(keycode);
        let utf8 = if pressed { state.key_get_utf8(keycode) } else { String::new() };
        let active = |n: &str| state.mod_name_is_active(n, STATE_MODS_EFFECTIVE);
        let ev = KeyEvent {
            keysym: ks.raw(),
            utf8,
            ctrl: active("Control") || active("Ctrl"),
            alt: active("Alt") || active("Mod1"),
            shift: active("Shift") || active("Lock"),
        };
        let _ = state.update_key(keycode, if pressed { KeyDirection::Down } else { KeyDirection::Up });
        ev
    }
}

fn is(ks: u32, target: u32) -> bool {
    ks == target
}

/// Encode a key press into bytes for the PTY.
pub fn encode_key(ev: &KeyEvent, modes: KeyModes) -> Vec<u8> {
    let ks = ev.keysym;
    if ks == 0 {
        return Vec::new();
    }
    let cursor = |normal: &[u8], app: &[u8]| -> Vec<u8> {
        if modes.app_cursor { app.to_vec() } else { normal.to_vec() }
    };
    let mut seq: Vec<u8> = if is(ks, KEY_Up) {
        cursor(b"\x1b[A", b"\x1bOA")
    } else if is(ks, KEY_Down) {
        cursor(b"\x1b[B", b"\x1bOB")
    } else if is(ks, KEY_Right) {
        cursor(b"\x1b[C", b"\x1bOC")
    } else if is(ks, KEY_Left) {
        cursor(b"\x1b[D", b"\x1bOD")
    } else if is(ks, KEY_Home) {
        cursor(b"\x1b[H", b"\x1bOH")
    } else if is(ks, KEY_End) {
        cursor(b"\x1b[F", b"\x1bOF")
    } else if is(ks, KEY_Page_Up) || is(ks, KEY_KP_Page_Up) {
        b"\x1b[5~".to_vec()
    } else if is(ks, KEY_Page_Down) || is(ks, KEY_KP_Page_Down) {
        b"\x1b[6~".to_vec()
    } else if is(ks, KEY_Insert) || is(ks, KEY_KP_Insert) {
        b"\x1b[2~".to_vec()
    } else if is(ks, KEY_Delete) || is(ks, KEY_KP_Delete) {
        b"\x1b[3~".to_vec()
    } else if is(ks, KEY_KP_Up) {
        cursor(b"\x1b[A", b"\x1bOA")
    } else if is(ks, KEY_KP_Down) {
        cursor(b"\x1b[B", b"\x1bOB")
    } else if is(ks, KEY_KP_Right) {
        cursor(b"\x1b[C", b"\x1bOC")
    } else if is(ks, KEY_KP_Left) {
        cursor(b"\x1b[D", b"\x1bOD")
    } else if is(ks, KEY_KP_Home) {
        cursor(b"\x1b[H", b"\x1bOH")
    } else if is(ks, KEY_KP_End) {
        cursor(b"\x1b[F", b"\x1bOF")
    } else if is(ks, KEY_BackSpace) {
        if ev.ctrl {
            vec![0x08]
        } else {
            vec![0x7f]
        }
    } else if is(ks, KEY_ISO_Left_Tab) {
        b"\x1b[Z".to_vec()
    } else if is(ks, KEY_Tab) {
        if ev.shift { b"\x1b[Z".to_vec() } else { vec![b'\t'] }
    } else if is(ks, KEY_Return) || is(ks, KEY_KP_Enter) {
        if modes.newline_mode { vec![b'\n'] } else { vec![b'\r'] }
    } else if is(ks, KEY_Escape) {
        vec![0x1b]
    } else if is(ks, KEY_space) && ev.ctrl {
        vec![0x00]
    } else if is(ks, KEY_F1) {
        b"\x1bOP".to_vec()
    } else if is(ks, KEY_F2) {
        b"\x1bOQ".to_vec()
    } else if is(ks, KEY_F3) {
        b"\x1bOR".to_vec()
    } else if is(ks, KEY_F4) {
        b"\x1bOS".to_vec()
    } else if is(ks, KEY_F5) {
        b"\x1b[15~".to_vec()
    } else if is(ks, KEY_F6) {
        b"\x1b[17~".to_vec()
    } else if is(ks, KEY_F7) {
        b"\x1b[18~".to_vec()
    } else if is(ks, KEY_F8) {
        b"\x1b[19~".to_vec()
    } else if is(ks, KEY_F9) {
        b"\x1b[20~".to_vec()
    } else if is(ks, KEY_F10) {
        b"\x1b[21~".to_vec()
    } else if is(ks, KEY_F11) {
        b"\x1b[23~".to_vec()
    } else if is(ks, KEY_F12) {
        b"\x1b[24~".to_vec()
    } else if is(ks, KEY_Print) {
        b"\x1b[32~".to_vec()
    } else if is(ks, KEY_Pause) {
        b"\x1b[29~".to_vec()
    } else if is(ks, KEY_Menu) {
        b"\x1b[29~".to_vec()
    } else {
        // Printable/text input.
        let mut out = Vec::new();
        if ev.ctrl {
            if let Some(c) = ev.utf8.chars().next() {
                let mapped = match c {
                    'a'..='z' => Some((c as u8) & 0x1f),
                    'A'..='Z' => Some((c as u8) & 0x1f),
                    ' ' | '@' | '2' => Some(0),
                    '[' | '3' => Some(0x1b),
                    '\\' | '4' => Some(0x1c),
                    ']' | '5' => Some(0x1d),
                    '^' | '6' => Some(0x1e),
                    '_' | '7' | '/' => Some(0x1f),
                    '8' => Some(0x7f),
                    _ => None,
                };
                if let Some(b) = mapped {
                    out.push(b);
                } else {
                    out.extend_from_slice(ev.utf8.as_bytes());
                }
            }
        } else {
            out.extend_from_slice(ev.utf8.as_bytes());
        }
        out
    };

    // Alt acts as ESC prefix for keys that don't already have special handling
    // (except when the sequence came from ctrl mapping).
    if ev.alt && !ev.ctrl {
        if seq.is_empty() {
            if let Some(c) = ev.utf8.chars().next() {
                let mut v = vec![0x1b];
                let mut b = [0u8; 4];
                v.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                seq = v;
            }
        } else if !seq.starts_with(b"\x1b") {
            let mut v = vec![0x1b];
            v.extend_from_slice(&seq);
            seq = v;
        }
    }
    seq
}

pub fn encode_mouse_sgr(code: u32, col: usize, row: usize, release: bool) -> Vec<u8> {
    format!("\x1b[<{};{};{}{}", code, col, row, if release { 'm' } else { 'M' }).into_bytes()
}

pub fn encode_mouse_legacy(code: u32, col: usize, row: usize, release: bool) -> Option<Vec<u8>> {
    if col > 223 || row > 223 {
        return None;
    }
    let b = if release { 3 } else { code & 0x7f };
    if b > 223 {
        return None;
    }
    Some(vec![0x1b, b'[', b'M', (b + 32) as u8, (col + 32) as u8, (row + 32) as u8])
}

#[cfg(test)]
mod tests {
    use super::*;
    use xkbcommon::xkb::{Context, Keymap, State};

    fn us_keyboard() -> Keyboard {
        let ctx = Context::new(xkb::CONTEXT_NO_FLAGS);
        let km = Keymap::new_from_names(&ctx, "evdev", "pc105", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS).expect("us keymap");
        Keyboard { ctx, state: Some(State::new(&km)), rate: 25, delay: 600 }
    }

    const MODES: KeyModes = KeyModes { app_cursor: false, newline_mode: false };

    #[test]
    fn typing_and_modifiers() {
        let mut kb = us_keyboard();
        let a = kb.key_event(30, true); // KEY_A
        assert_eq!(a.utf8, "a");
        assert_eq!(encode_key(&a, MODES), b"a");
        kb.key_event(30, false);

        // hold left shift (evdev 42 = KEY_LEFTSHIFT)
        kb.key_event(42, true);
        kb.update_mods(1, 0, 0, 0);
        let up = kb.key_event(30, true);
        assert_eq!(up.utf8, "A");
        assert!(up.shift && !up.ctrl);
        assert_eq!(encode_key(&up, MODES), b"A");
        kb.key_event(30, false);

        // ctrl + shift
        kb.update_mods(5, 0, 0, 0);
        let c = kb.key_event(46, true); // KEY_C
        assert!(c.ctrl && c.shift);
        assert!(c.keysym == 'C' as u32 || c.keysym == 'c' as u32, "keysym {:x}", c.keysym);
        // ctrl-a control byte
        kb.update_mods(4, 0, 0, 0);
        kb.key_event(42, false);
        let a2 = kb.key_event(30, true);
        assert!(a2.ctrl && !a2.shift);
        assert_eq!(encode_key(&a2, MODES), vec![0x01]);
    }

    #[test]
    fn mouse_encodings() {
        assert_eq!(encode_mouse_sgr(0, 5, 3, false), b"\x1b[<0;5;3M");
        assert_eq!(encode_mouse_sgr(0, 5, 3, true), b"\x1b[<0;5;3m");
        assert_eq!(encode_mouse_sgr(64 | 16, 1, 1, false), b"\x1b[<80;1;1M");
        assert_eq!(encode_mouse_sgr(35, 2, 4, false), b"\x1b[<35;2;4M");
        assert_eq!(encode_mouse_legacy(0, 2, 3, false).unwrap(), vec![0x1b, b'[', b'M', 32, 34, 35]);
        assert_eq!(encode_mouse_legacy(2, 2, 3, true).unwrap(), vec![0x1b, b'[', b'M', 35, 34, 35]);
        assert!(encode_mouse_legacy(0, 224, 1, false).is_none());
    }

    #[test]
    fn special_keys() {
        let mut kb = us_keyboard();
        // KEY_LEFT = 105, KEY_UP = 103, KEY_F1 = 59, KEY_ENTER = 28, KEY_BACKSPACE = 14
        let left = kb.key_event(105, true);
        assert_eq!(encode_key(&left, MODES), b"\x1b[D");
        let app = KeyModes { app_cursor: true, ..MODES };
        assert_eq!(encode_key(&left, app), b"\x1bOD");
        let up = kb.key_event(103, true);
        assert_eq!(encode_key(&up, MODES), b"\x1b[A");
        let f1 = kb.key_event(59, true);
        assert_eq!(encode_key(&f1, MODES), b"\x1bOP");
        let enter = kb.key_event(28, true);
        assert_eq!(encode_key(&enter, MODES), b"\r");
        let bs = kb.key_event(14, true);
        assert_eq!(encode_key(&bs, MODES), vec![0x7f]);
        // alt+b -> ESC b
        let b = kb.key_event(48, true);
        let mut alt_b = b.clone();
        alt_b.alt = true;
        assert_eq!(encode_key(&alt_b, MODES), b"\x1bb");
    }
}
