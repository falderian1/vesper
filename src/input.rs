//! Keyboard translation: xkbcommon keymap -> key events -> PTY byte sequences.

use std::os::fd::OwnedFd;
use xkbcommon::xkb::compose::{State as ComposeState, Status as ComposeStatus, Table as ComposeTable, COMPILE_NO_FLAGS, STATE_NO_FLAGS};
use xkbcommon::xkb::keysyms::*;
use xkbcommon::xkb::{
    self, Context, KeyDirection, Keymap, STATE_MODS_EFFECTIVE, State,
};
use std::os::fd::AsRawFd;

pub struct Keyboard {
    ctx: Context,
    state: Option<State>,
    us_state: Option<State>,
    pending_keymap: Option<(OwnedFd, u32)>,
    pending_mods: Option<(u32, u32, u32, u32)>,
    raw_mods: u32,
    dead: Option<u32>,
    locale: String,
    compose: Option<ComposeState>,
    pub rate: i32,
    pub delay: i32,
}

#[derive(Clone, Debug, Default)]
pub struct KeyEvent {
    pub keysym: u32,
    pub base_keysym: u32,
    pub utf8: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub release: bool,
}

#[derive(Clone, Copy)]
pub struct KeyModes {
    pub app_cursor: bool,
    pub newline_mode: bool,
    pub backspace_bs: bool,
    pub kitty_flags: u32,
    pub app_keypad: bool,
    pub modify_other_keys: u8,
}

fn build_us_state() -> Option<State> {
    // `self.ctx` disables default XKB includes for lazy loading; compiling a
    // keymap by name needs a regular context.
    let ctx = Context::new(xkb::CONTEXT_NO_FLAGS);
    Keymap::new_from_names(&ctx, "evdev", "pc105", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
        .map(|km| State::new(&km))
}

#[cfg(test)]
pub(crate) fn test_keyboard(layout: &str) -> Option<Keyboard> {
    let ctx = Context::new(xkb::CONTEXT_NO_FLAGS);
    let km = Keymap::new_from_names(&ctx, "evdev", "pc105", layout, "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)?;
    Some(Keyboard {
        ctx,
        state: Some(State::new(&km)),
        us_state: build_us_state(),
        pending_keymap: None,
        pending_mods: None,
        raw_mods: 0,
        dead: None,
        locale: "C.UTF-8".into(),
        compose: None,
        rate: 25,
        delay: 600,
    })
}

#[cfg(test)]
pub(crate) fn test_us_keycode_for(keysym: u32) -> Option<u32> {
    static MAP: std::sync::OnceLock<Vec<(u32, u32)>> = std::sync::OnceLock::new();
    let map = MAP.get_or_init(|| {
        let Some(us) = build_us_state() else { return Vec::new() };
        (0u32..=255)
            .filter_map(|ev| {
                let sym = us.key_get_one_sym(xkb::Keycode::new(ev + 8)).raw();
                (sym != 0).then_some((sym, ev))
            })
            .collect()
    });
    let lower = |k: u32| if (0x41..=0x5a).contains(&k) { k + 32 } else { k };
    let want = lower(keysym);
    map.iter()
        .find(|(sym, _)| lower(*sym) == want)
        .map(|(_, ev)| *ev)
}

impl Keyboard {
    /// Human-readable pending dead-key accent for the status bar, if any.
    pub fn dead_pending(&self) -> Option<char> {
        self.dead.and_then(dead_spacing)
    }
    pub fn new() -> Keyboard {
        let ctx = Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES);
        let locale = std::env::var("LC_ALL").ok().filter(|s| !s.is_empty())
            .or_else(|| std::env::var("LC_CTYPE").ok().filter(|s| !s.is_empty()))
            .or_else(|| std::env::var("LANG").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| "C.UTF-8".to_string());
        Keyboard {
            ctx,
            state: None,
            us_state: None,
            pending_keymap: None,
            pending_mods: None,
            raw_mods: 0,
            dead: None,
            locale,
            compose: None,
            rate: 25,
            delay: 600,
        }
    }

    /// Load the XKB compose table on first use (Multi_key); saves ~hundreds of KB at idle.
    fn ensure_compose(&mut self) -> Option<&mut ComposeState> {
        if self.compose.is_none() {
            let table = ComposeTable::new_from_locale(
                &self.ctx,
                std::ffi::OsStr::new(&self.locale),
                COMPILE_NO_FLAGS,
            )
            .or_else(|_| {
                ComposeTable::new_from_locale(&self.ctx, std::ffi::OsStr::new("C"), COMPILE_NO_FLAGS)
            })
            .ok()?;
            self.compose = Some(ComposeState::new(&table, STATE_NO_FLAGS));
        }
        self.compose.as_mut()
    }

    /// Defer keymap parsing until the first key or modifier query; keeps idle heap lower.
    pub fn set_keymap(&mut self, fd: OwnedFd, format: u32) {
        self.state = None;
        self.pending_keymap = Some((fd, format));
    }

    fn ensure_keymap(&mut self) {
        if self.state.is_some() {
            return;
        }
        let Some((fd, format)) = self.pending_keymap.take() else { return };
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
            let mut st = State::new(&km);
            if let Some((d, l, lo, g)) = self.pending_mods.take() {
                st.update_mask(d, l, lo, 0, 0, g);
            }
            self.state = Some(st);
            // US layout state used only as a layout-independent fallback for
            // shortcuts (Ctrl/Alt+key keeps working when the active group differs).
            self.us_state = build_us_state();
        }
    }

    pub fn update_mods(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        self.raw_mods = depressed | latched | locked;
        self.pending_mods = Some((depressed, latched, locked, group));
        if let Some(st) = self.state.as_mut() {
            st.update_mask(depressed, latched, locked, 0, 0, group);
        }
    }

    pub fn mod_active(&self, name: &str) -> bool {
        if let Some(st) = self.state.as_ref() {
            return st.mod_name_is_active(name, STATE_MODS_EFFECTIVE);
        }
        let mask = match name {
            "Shift" => 1,
            "Lock" => 2,
            "Control" | "Ctrl" => 4,
            "Alt" | "Mod1" => 8,
            "Mod2" => 16,
            "Mod3" => 32,
            "Mod4" => 64,
            "Mod5" => 128,
            _ => return false,
        };
        self.raw_mods & mask != 0
    }

    /// Handle an evdev keycode (already +8 adjusted here). Returns the key event and press state.
    pub fn key_event(&mut self, evdev_key: u32, pressed: bool) -> KeyEvent {
        self.ensure_keymap();
        let keycode = xkb::Keycode::new(evdev_key + 8);
        let Some(state) = self.state.as_mut() else { return KeyEvent::default() };
        let ks = state.key_get_one_sym(keycode).raw();
        let base_ks = self
            .us_state
            .as_ref()
            .map(|us| us.key_get_one_sym(keycode).raw())
            .filter(|k| *k != 0)
            .unwrap_or(ks);
        let raw_utf8 = if pressed { state.key_get_utf8(keycode) } else { String::new() };
        let active = |n: &str| state.mod_name_is_active(n, STATE_MODS_EFFECTIVE);
        let mut ev = KeyEvent {
            keysym: ks,
            base_keysym: base_ks,
            utf8: raw_utf8.clone(),
            ctrl: active("Control") || active("Ctrl"),
            alt: active("Alt") || active("Mod1"),
            // Lock is intentionally excluded: the keymap already applies it to
            // utf8/keysym, and shortcuts (Alt+1..9) must not break with Caps Lock.
            shift: active("Shift"),
            release: !pressed,
        };
        let _ = state.update_key(keycode, if pressed { KeyDirection::Down } else { KeyDirection::Up });
        if pressed {
            if is_dead_key(ks) {
                self.dead = Some(ks);
                ev.keysym = 0;
                ev.utf8.clear();
                return ev;
            }
            if let Some(d) = self.dead {
                let base = raw_utf8.chars().next();
                // Modifier-only presses and Ctrl/Alt chords don't consume a
                // pending dead key: keep it armed for the next printable key.
                if is_modifier_keysym(ks) || ev.ctrl || ev.alt || (base.is_none() && ev.shift) {
                    return ev;
                }
                let mut composed = None;
                if let Some(cs) = self.ensure_compose() {
                    cs.reset();
                    let _ = cs.feed(xkb::Keysym::new(d));
                    let _ = cs.feed(xkb::Keysym::new(ks));
                    if matches!(cs.status(), ComposeStatus::Composed) {
                        let text = cs.utf8();
                        let sym = cs.keysym();
                        composed = text.and_then(|s| s.chars().next().map(|c| (c, sym)));
                    }
                    cs.reset();
                }
                if let Some((ch, sym)) = composed {
                    self.dead = None;
                    ev.keysym = sym.map(|k| k.raw()).unwrap_or(ch as u32);
                    ev.utf8 = ch.to_string();
                    return ev;
                }
                if let Some(base) = base {
                    self.dead = None;
                    if let Some(ch) = compose_dead(d, base) {
                        ev.keysym = ch as u32;
                        ev.utf8 = ch.to_string();
                    } else {
                        // Fallback: emit the spacing accent followed by the base
                        // character instead of silently dropping the dead key.
                        let accent = dead_spacing(d).unwrap_or(' ');
                        ev.keysym = accent as u32;
                        ev.utf8 = format!("{}{}", accent, base);
                    }
                    return ev;
                }
                // Non-printable key (navigation/function): keep the dead key armed
                // and pass the key through unchanged.
                return ev;
            }
            if self.compose.is_some() || ks == KEY_Multi_key {
                if let Some(cs) = self.ensure_compose() {
                    let _ = cs.feed(xkb::Keysym::new(ks));
                    match cs.status() {
                        ComposeStatus::Composing => {
                            ev.keysym = 0;
                            ev.utf8.clear();
                            return ev;
                        }
                        ComposeStatus::Composed => {
                            if let Some(s) = cs.utf8() {
                                ev.utf8 = s;
                            }
                            if let Some(k) = cs.keysym() {
                                ev.keysym = k.raw();
                            }
                            cs.reset();
                            return ev;
                        }
                        ComposeStatus::Cancelled => cs.reset(),
                        ComposeStatus::Nothing => {}
                    }
                }
            }
        }
        ev
    }
}

fn dead_spacing(dead: u32) -> Option<char> {
    match dead {
        x if x == KEY_dead_grave => Some('`'),
        x if x == KEY_dead_acute => Some('´'),
        x if x == KEY_dead_circumflex => Some('^'),
        x if x == KEY_dead_tilde => Some('~'),
        x if x == KEY_dead_diaeresis => Some('¨'),
        x if x == KEY_dead_cedilla => Some('¸'),
        x if x == KEY_dead_caron => Some('ˇ'),
        x if x == KEY_dead_abovering => Some('°'),
        x if x == KEY_dead_macron => Some('¯'),
        x if x == KEY_dead_breve => Some('˘'),
        x if x == KEY_dead_doubleacute => Some('˝'),
        x if x == KEY_dead_abovedot => Some('˙'),
        x if x == KEY_dead_stroke => Some('/'),
        x if x == KEY_dead_belowdot => Some('̣'),
        x if x == KEY_dead_hook => Some('̉'),
        x if x == KEY_dead_horn => Some('̛'),
        _ => None,
    }
}

fn is_modifier_keysym(ks: u32) -> bool {
    (0xffe1..=0xffee).contains(&ks) || ks == KEY_ISO_Level3_Shift || ks == KEY_Mode_switch
}

fn is_dead_key(ks: u32) -> bool {
    (0xfe50..=0xfe93).contains(&ks)
}

fn compose_dead(dead: u32, base: char) -> Option<char> {
    let lower = base.to_ascii_lowercase();
    let table: &[(char, char)] = match dead {
        x if x == KEY_dead_grave => &[
            ('a', 'à'), ('e', 'è'), ('i', 'ì'), ('o', 'ò'), ('u', 'ù'),
            ('ă', 'ằ'), ('â', 'ầ'), ('ê', 'ề'), ('ô', 'ồ'), ('ơ', 'ờ'), ('ư', 'ừ'),
        ],
        x if x == KEY_dead_acute => &[
            ('a', 'á'), ('c', 'ć'), ('e', 'é'), ('i', 'í'), ('n', 'ń'), ('o', 'ó'),
            ('s', 'ś'), ('u', 'ú'), ('y', 'ý'), ('z', 'ź'),
            ('ă', 'ắ'), ('â', 'ấ'), ('ê', 'ế'), ('ô', 'ố'), ('ơ', 'ớ'), ('ư', 'ứ'),
        ],
        x if x == KEY_dead_circumflex => &[
            ('a', 'â'), ('c', 'ĉ'), ('e', 'ê'), ('g', 'ĝ'), ('h', 'ĥ'), ('i', 'î'),
            ('j', 'ĵ'), ('o', 'ô'), ('s', 'ŝ'), ('u', 'û'), ('w', 'ŵ'), ('y', 'ŷ'),
        ],
        x if x == KEY_dead_tilde => &[
            ('a', 'ã'), ('n', 'ñ'), ('o', 'õ'),
            ('ă', 'ẵ'), ('â', 'ẫ'), ('ê', 'ễ'), ('ô', 'ỗ'), ('ơ', 'ỡ'), ('ư', 'ữ'),
        ],
        x if x == KEY_dead_diaeresis => &[('a', 'ä'), ('e', 'ë'), ('i', 'ï'), ('o', 'ö'), ('u', 'ü'), ('y', 'ÿ')],
        x if x == KEY_dead_cedilla => &[('c', 'ç'), ('s', 'ş'), ('t', 'ţ')],
        x if x == KEY_dead_caron => &[('c', 'č'), ('d', 'ď'), ('e', 'ě'), ('n', 'ň'), ('r', 'ř'), ('s', 'š'), ('t', 'ť'), ('z', 'ž')],
        x if x == KEY_dead_abovering => &[('a', 'å'), ('u', 'ů')],
        x if x == KEY_dead_macron => &[('a', 'ā'), ('e', 'ē'), ('i', 'ī'), ('o', 'ō'), ('u', 'ū')],
        x if x == KEY_dead_breve => &[('a', 'ă'), ('e', 'ĕ'), ('g', 'ğ'), ('i', 'ĭ'), ('o', 'ŏ'), ('u', 'ŭ')],
        x if x == KEY_dead_horn => &[('o', 'ơ'), ('u', 'ư')],
        x if x == KEY_dead_hook => &[('a', 'ả'), ('ă', 'ẳ'), ('â', 'ẩ'), ('e', 'ẻ'), ('ê', 'ể'), ('i', 'ỉ'), ('o', 'ỏ'), ('ô', 'ổ'), ('ơ', 'ở'), ('u', 'ủ'), ('ư', 'ử'), ('y', 'ỷ')],
        x if x == KEY_dead_belowdot => &[('a', 'ạ'), ('ă', 'ặ'), ('â', 'ậ'), ('e', 'ẹ'), ('ê', 'ệ'), ('i', 'ị'), ('o', 'ọ'), ('ô', 'ộ'), ('ơ', 'ợ'), ('u', 'ụ'), ('ư', 'ự'), ('y', 'ỵ')],
        x if x == KEY_dead_doubleacute => &[('o', 'ő'), ('u', 'ű')],
        _ => &[],
    };
    if base == ' ' {
        return match dead {
            x if x == KEY_dead_grave => Some('`'),
            x if x == KEY_dead_acute => Some('´'),
            x if x == KEY_dead_circumflex => Some('^'),
            x if x == KEY_dead_tilde => Some('~'),
            x if x == KEY_dead_diaeresis => Some('¨'),
            x if x == KEY_dead_cedilla => Some('¸'),
            x if x == KEY_dead_caron => Some('ˇ'),
            x if x == KEY_dead_abovering => Some('°'),
            _ => None,
        };
    }
    let ch = table.iter().find(|(b, _)| *b == lower).map(|(_, c)| *c)?;
    if base.is_uppercase() {
        ch.to_uppercase().next()
    } else {
        Some(ch)
    }
}

fn is(ks: u32, target: u32) -> bool {
    ks == target
}

fn shifted_base(c: char) -> char {
    match c {
        '!' => '1', '@' => '2', '#' => '3', '$' => '4', '%' => '5', '^' => '6', '&' => '7',
        '*' => '8', '(' => '9', ')' => '0', '_' => '-', '+' => '=', '{' => '[', '}' => ']',
        '|' => '\\', ':' => ';', '"' => '\'', '<' => ',', '>' => '.', '?' => '/', '~' => '`',
        _ => c,
    }
}

fn kitty_codepoint(ev: &KeyEvent) -> Option<u32> {
    let k = ev.keysym;
    if k == KEY_space { return Some(32); }
    if (0x21..=0x7e).contains(&k) {
        let c = k as u8 as char;
        if ev.shift {
            return Some(if c.is_ascii_uppercase() { c.to_ascii_lowercase() } else { shifted_base(c) } as u32);
        }
        return Some(k);
    }
    ev.utf8.chars().next().map(|c| {
        let c = if ev.shift && c.is_ascii_uppercase() { c.to_ascii_lowercase() } else { c };
        c as u32
    })
}

fn kitty_seq(code: u32, alt: Option<u32>, mods: u32, ev: &KeyEvent, flags: u32) -> Vec<u8> {
    let mut s = format!("\x1b[{}", code);
    if let Some(a) = alt {
        s.push_str(&format!(":{}", a));
    }
    let text = if flags & 16 != 0 {
        ev.utf8.chars().next().map(|c| c as u32)
    } else {
        None
    };
    let need_mods = mods != 1 || flags & 2 != 0;
    if need_mods {
        let mods_part = if flags & 2 != 0 {
            let event_type = if ev.release { 3 } else { 1 };
            format!("{}:{}", mods, event_type)
        } else {
            format!("{}", mods)
        };
        s.push_str(&format!(";{}", mods_part));
        if let Some(t) = text {
            s.push_str(&format!(";{}", t));
        }
    } else if let Some(t) = text {
        s.push_str(&format!(";{};{}", mods, t));
    }
    s.push('u');
    s.into_bytes()
}

fn encode_kitty(ev: &KeyEvent, modes: KeyModes) -> Option<Vec<u8>> {
    let f = modes.kitty_flags;
    if f == 0 { return None; }
    let mods = 1 + (ev.shift as u32) + ((ev.alt as u32) << 1) + ((ev.ctrl as u32) << 2);
    let all = f & 8 != 0;
    let disambig = f & 1 != 0;
    let report_events = f & 2 != 0;
    let alt_keys = f & 4 != 0;
    let ks = ev.keysym;
    // Alternate key code: report the shifted/unicode form when flag 4 is set.
    let alt_of = |code: u32| -> Option<u32> {
        if !alt_keys {
            return None;
        }
        let shifted = ev.utf8.chars().next().map(|c| c as u32).or_else(|| {
            if ev.shift && (0x21..=0x7e).contains(&code) {
                Some(code)
            } else {
                None
            }
        });
        shifted.filter(|s| *s != code)
    };
    let special = match ks {
        KEY_Escape => Some(27u32),
        KEY_Return | KEY_KP_Enter => Some(13),
        KEY_Tab => Some(9),
        KEY_BackSpace => Some(127),
        _ => None,
    };
    if let Some(code) = special {
        if all || disambig || mods > 1 || report_events {
            return Some(kitty_seq(code, alt_of(code), mods, ev, f));
        }
    }
    let arrow = match ks {
        KEY_Up => Some('A'), KEY_Down => Some('B'), KEY_Right => Some('C'), KEY_Left => Some('D'),
        KEY_Home => Some('H'), KEY_End => Some('F'),
        _ => None,
    };
    if let Some(ch) = arrow {
        if mods > 1 || all || report_events {
            if report_events {
                let ev_type = if ev.release { 3 } else { 1 };
                return Some(format!("\x1b[1;{}:{}{}", mods, ev_type, ch).into_bytes());
            }
            return Some(format!("\x1b[1;{}{}", mods, ch).into_bytes());
        }
    }
    let tilde = match ks {
        KEY_Insert => Some(2u32), KEY_Delete => Some(3), KEY_Page_Up => Some(5), KEY_Page_Down => Some(6),
        KEY_F5 => Some(15), KEY_F6 => Some(17), KEY_F7 => Some(18), KEY_F8 => Some(19),
        KEY_F9 => Some(20), KEY_F10 => Some(21), KEY_F11 => Some(23), KEY_F12 => Some(24),
        _ => None,
    };
    if let Some(code) = tilde {
        if mods > 1 || all || report_events {
            if report_events {
                let ev_type = if ev.release { 3 } else { 1 };
                return Some(format!("\x1b[{};{}:{}~", code, mods, ev_type).into_bytes());
            }
            return Some(format!("\x1b[{};{}~", code, mods).into_bytes());
        }
    }
    if let Some(code) = kitty_codepoint(ev) {
        let plain_text_key = !ev.ctrl && !ev.alt && !ev.shift;
        if all
            || report_events
            || ((!plain_text_key) && (disambig || ev.ctrl || ev.alt || ev.shift))
        {
            return Some(kitty_seq(code, alt_of(code), mods, ev, f));
        }
    }
    None
}

/// Encode a key press into bytes for the PTY.
pub fn encode_key(ev: &KeyEvent, modes: KeyModes) -> Vec<u8> {
    let ks = ev.keysym;
    if ks == 0 {
        return Vec::new();
    }
    if let Some(seq) = encode_kitty(ev, modes) {
        return seq;
    }
    let mod_num = 1 + ev.shift as u32 + 2 * ev.alt as u32 + 4 * ev.ctrl as u32;
    let cursor = |ch: char| -> Vec<u8> {
        if mod_num > 1 {
            format!("\x1b[1;{}{}", mod_num, ch).into_bytes()
        } else if modes.app_cursor {
            format!("\x1bO{}", ch).into_bytes()
        } else {
            format!("\x1b[{}", ch).into_bytes()
        }
    };
    let tilde = |code: u32| -> Vec<u8> {
        if mod_num > 1 {
            format!("\x1b[{};{}~", code, mod_num).into_bytes()
        } else {
            format!("\x1b[{}~", code).into_bytes()
        }
    };
    // xterm modifyOtherKeys format 2: CSI 27 ; mods ; codepoint ~ for modified keys.
    if modes.modify_other_keys != 0 && (ev.ctrl || ev.alt) && !ev.utf8.is_empty() {
        if let Some(ch) = ev.utf8.chars().next() {
            if !ch.is_control() {
                let mods = 1 + ev.shift as u32 + 2 * ev.alt as u32 + 4 * ev.ctrl as u32;
                return format!("\x1b[27;{};{}~", mods, ch as u32).into_bytes();
            }
        }
    }
    // Application keypad mode (DECPAM/DECKPAM): numeric keypad transmits SS3 sequences.
    if modes.app_keypad && !ev.ctrl && !ev.alt && !ev.shift {
        let kp = match ks {
            KEY_KP_0 => Some(b'p'), KEY_KP_1 => Some(b'q'), KEY_KP_2 => Some(b'r'),
            KEY_KP_3 => Some(b's'), KEY_KP_4 => Some(b't'), KEY_KP_5 => Some(b'u'),
            KEY_KP_6 => Some(b'v'), KEY_KP_7 => Some(b'w'), KEY_KP_8 => Some(b'x'),
            KEY_KP_9 => Some(b'y'),
            KEY_KP_Decimal => Some(b'n'), KEY_KP_Separator => Some(b'l'),
            KEY_KP_Add => Some(b'k'), KEY_KP_Subtract => Some(b'm'),
            KEY_KP_Multiply => Some(b'j'), KEY_KP_Divide => Some(b'o'),
            KEY_KP_Enter => Some(b'M'),
            _ => None,
        };
        if let Some(c) = kp {
            return vec![0x1b, b'O', c];
        }
    }
    let mut seq: Vec<u8> = if is(ks, KEY_Up) {
        cursor('A')
    } else if is(ks, KEY_Down) {
        cursor('B')
    } else if is(ks, KEY_Right) {
        cursor('C')
    } else if is(ks, KEY_Left) {
        cursor('D')
    } else if is(ks, KEY_Home) {
        cursor('H')
    } else if is(ks, KEY_End) {
        cursor('F')
    } else if is(ks, KEY_Page_Up) || is(ks, KEY_KP_Page_Up) {
        tilde(5)
    } else if is(ks, KEY_Page_Down) || is(ks, KEY_KP_Page_Down) {
        tilde(6)
    } else if is(ks, KEY_Insert) || is(ks, KEY_KP_Insert) {
        tilde(2)
    } else if is(ks, KEY_Delete) || is(ks, KEY_KP_Delete) {
        tilde(3)
    } else if is(ks, KEY_KP_Up) {
        cursor('A')
    } else if is(ks, KEY_KP_Down) {
        cursor('B')
    } else if is(ks, KEY_KP_Right) {
        cursor('C')
    } else if is(ks, KEY_KP_Left) {
        cursor('D')
    } else if is(ks, KEY_KP_Home) {
        cursor('H')
    } else if is(ks, KEY_KP_End) {
        cursor('F')
    } else if is(ks, KEY_BackSpace) {
        if ev.ctrl || modes.backspace_bs {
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
    } else if is(ks, KEY_Pause) || is(ks, KEY_Menu) {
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
    // (Alt+Ctrl+a sends ESC + control byte; already-ESC sequences are not doubled).
    if ev.alt {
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

pub fn encode_mouse_utf8(code: u32, col: usize, row: usize, release: bool) -> Option<Vec<u8>> {
    let b = if release { 3 } else { code & 0x7f };
    let mut out = vec![0x1b, b'[', b'M'];
    for cp in [b + 32, col as u32 + 32, row as u32 + 32] {
        let c = char::from_u32(cp)?;
        let mut buf = [0u8; 4];
        out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }
    Some(out)
}

pub fn encode_mouse_urxvt(code: u32, col: usize, row: usize, release: bool) -> Vec<u8> {
    let b = if release { 3 } else { code & 0x7f };
    format!("\x1b[{};{};{}M", b + 32, col, row).into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use xkbcommon::xkb::{Context, Keymap, State};

    fn us_keyboard() -> Keyboard {
        let ctx = Context::new(xkb::CONTEXT_NO_FLAGS);
        let km = Keymap::new_from_names(&ctx, "evdev", "pc105", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS).expect("us keymap");
        Keyboard {
            ctx,
            state: Some(State::new(&km)),
            us_state: build_us_state(),
            pending_keymap: None,
            pending_mods: None,
            raw_mods: 0,
            dead: None,
            locale: "C.UTF-8".into(),
            compose: None,
            rate: 25,
            delay: 600,
        }
    }

    fn layout_keyboard(layout: &str) -> Option<Keyboard> {
        test_keyboard(layout)
    }

    const MODES: KeyModes = KeyModes {
        app_cursor: false,
        newline_mode: false,
        backspace_bs: false,
        kitty_flags: 0,
        app_keypad: false,
        modify_other_keys: 0,
    };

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
    fn us_layout_fallback_compiles_without_default_includes() {
        let Some(us) = build_us_state() else { return };
        let sym = us.key_get_one_sym(xkb::Keycode::new(20 + 8)).raw();
        assert!(sym == 't' as u32 || sym == 'T' as u32, "sym {:x}", sym);
    }

    #[test]
    fn ru_layout_ctrl_shift_v_keeps_us_base_keysym() {
        let Some(mut kb) = layout_keyboard("us,ru") else { return };
        // Shift+Ctrl held, active group switched to Russian (group 1).
        kb.update_mods(5, 0, 0, 1);
        let ev = kb.key_event(47, true); // physical KEY_V
        assert!(ev.ctrl && ev.shift);
        assert_ne!(ev.keysym, 'v' as u32, "keysym unexpectedly US");
        assert_eq!(ev.base_keysym, 'v' as u32);
    }

    #[test]
    fn backspace_and_newline_modes() {
        let bs = KeyEvent { keysym: KEY_BackSpace, ..Default::default() };
        assert_eq!(encode_key(&bs, MODES), vec![0x7f]);
        let bs_mode = KeyModes { backspace_bs: true, ..MODES };
        assert_eq!(encode_key(&bs, bs_mode), vec![0x08]);
        let enter = KeyEvent { keysym: KEY_Return, ..Default::default() };
        assert_eq!(encode_key(&enter, MODES), vec![b'\r']);
        let nl_mode = KeyModes { newline_mode: true, ..MODES };
        assert_eq!(encode_key(&enter, nl_mode), vec![b'\n']);
    }

    #[test]
    fn modify_other_keys_encoding() {
        let ev = KeyEvent { keysym: 'a' as u32, base_keysym: 'a' as u32, utf8: "a".into(), ctrl: true, ..Default::default() };
        let modes = KeyModes { modify_other_keys: 2, ..MODES };
        assert_eq!(encode_key(&ev, modes), b"\x1b[27;5;97~");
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
        assert_eq!(encode_mouse_utf8(0, 2, 3, false).unwrap(), b"\x1b[M \"#");
        assert_eq!(encode_mouse_utf8(0, 200, 3, false).unwrap(), b"\x1b[M \xc3\xa8#");
        assert_eq!(encode_mouse_urxvt(0, 2, 3, false), b"\x1b[32;2;3M");
    }


    #[test]
    fn kitty_keyboard_encoding() {
        let mut kb = us_keyboard();
        let kitty = KeyModes { app_cursor: false, newline_mode: false, kitty_flags: 1, app_keypad: false, ..MODES };
        kb.update_mods(5, 0, 0, 0);
        let c = kb.key_event(46, true);
        assert_eq!(encode_key(&c, kitty), b"\x1b[99;6u");
        kb.update_mods(0, 0, 0, 0);
        kb.key_event(46, false);
        let enter = KeyEvent { keysym: KEY_Return, ctrl: false, ..Default::default() };
        assert_eq!(encode_key(&enter, kitty), b"\x1b[13u");
        let all = KeyModes { kitty_flags: 8, ..kitty };
        let a = KeyEvent { keysym: 'a' as u32, utf8: "a".into(), ..Default::default() };
        assert_eq!(encode_key(&a, all), b"\x1b[97u");
        let up = KeyEvent { keysym: KEY_Up, ctrl: true, ..Default::default() };
        assert_eq!(encode_key(&up, kitty), b"\x1b[1;5A");
    }

    #[test]
    fn dead_keys_compose() {
        assert_eq!(compose_dead(KEY_dead_acute, 'e'), Some('é'));
        assert_eq!(compose_dead(KEY_dead_acute, 'E'), Some('É'));
        assert_eq!(compose_dead(KEY_dead_grave, 'a'), Some('à'));
        assert_eq!(compose_dead(KEY_dead_circumflex, 'o'), Some('ô'));
        assert_eq!(compose_dead(KEY_dead_tilde, 'n'), Some('ñ'));
        assert_eq!(compose_dead(KEY_dead_diaeresis, 'u'), Some('ü'));
        assert_eq!(compose_dead(KEY_dead_cedilla, 'c'), Some('ç'));
        assert_eq!(compose_dead(KEY_dead_acute, ' '), Some('´'));
        assert_eq!(compose_dead(KEY_dead_acute, 'x'), None);
        assert!(is_dead_key(KEY_dead_grave));
        assert!(!is_dead_key(0x41));
    }

    #[test]
    fn compose_table_loads_lazily() {
        let mut kb = us_keyboard();
        assert!(kb.compose.is_none());
        let Some(cs) = kb.ensure_compose() else { return };
        let _ = cs.feed(xkb::Keysym::new(KEY_Multi_key));
        assert!(matches!(cs.status(), ComposeStatus::Composing));
        let _ = cs.feed(xkb::Keysym::new(KEY_apostrophe));
        let _ = cs.feed(xkb::Keysym::new('e' as u32));
        assert!(matches!(cs.status(), ComposeStatus::Composed));
        assert_eq!(cs.utf8().as_deref(), Some("é"));
    }

    #[test]
    fn raw_modifiers_without_keymap() {
        let mut kb = us_keyboard();
        kb.state = None;
        kb.update_mods(5, 0, 0, 0);
        assert!(kb.mod_active("Shift"));
        assert!(kb.mod_active("Control"));
        assert!(!kb.mod_active("Alt"));
        kb.update_mods(0, 0, 0, 0);
        assert!(!kb.mod_active("Shift"));
    }

    #[test]
    fn kitty_events_alt_and_app_keypad() {
        let events = KeyModes { app_cursor: false, newline_mode: false, kitty_flags: 2, app_keypad: false, ..MODES };
        let press = KeyEvent { keysym: 'a' as u32, utf8: "a".into(), ..Default::default() };
        assert_eq!(encode_key(&press, events), b"\x1b[97;1:1u");
        let release = KeyEvent { keysym: 'a' as u32, utf8: "a".into(), release: true, ..Default::default() };
        assert_eq!(encode_key(&release, events), b"\x1b[97;1:3u");

        let alt_modes = KeyModes { app_cursor: false, newline_mode: false, kitty_flags: 4, app_keypad: false, ..MODES };
        let shifted = KeyEvent { keysym: 'a' as u32, utf8: "A".into(), shift: true, ..Default::default() };
        assert_eq!(encode_key(&shifted, alt_modes), b"\x1b[97:65;2u");

        let kp = KeyEvent { keysym: KEY_KP_1, utf8: "1".into(), ..Default::default() };
        let app_kp = KeyModes { app_keypad: true, ..MODES };
        assert_eq!(encode_key(&kp, app_kp), b"\x1bOq");
        assert_eq!(encode_key(&kp, MODES), b"1");

        let ctrl_alt = KeyEvent { keysym: 'a' as u32, utf8: "a".into(), ctrl: true, alt: true, ..Default::default() };
        assert_eq!(encode_key(&ctrl_alt, MODES), vec![0x1b, 0x01]);
    }

    #[test]
    fn dead_marks_expand_and_fallback() {
        assert_eq!(compose_dead(KEY_dead_acute, 'ă'), Some('ắ'));
        assert_eq!(compose_dead(KEY_dead_acute, 'q'), None);
        assert_eq!(dead_spacing(KEY_dead_acute), Some('´'));
        assert!(is_dead_key(KEY_dead_acute));
    }

    #[test]
    fn dead_key_survives_modifier_and_non_printable_keys() {
        let Some(mut kb) = layout_keyboard("us") else { return };
        kb.dead = Some(KEY_dead_acute);
        kb.update_mods(1, 0, 0, 0);
        let shift_press = kb.key_event(42, true); // Left Shift
        assert!(is_modifier_keysym(shift_press.keysym));
        assert_eq!(kb.dead, Some(KEY_dead_acute), "Shift press must not consume dead key");
        kb.update_mods(0, 0, 0, 0);
        kb.key_event(42, false);
        let right_press = kb.key_event(106, true); // Right arrow
        assert_eq!(right_press.keysym, KEY_Right);
        assert_eq!(kb.dead, Some(KEY_dead_acute), "navigation key must not consume dead key");
        kb.key_event(106, false);
        let e = kb.key_event(18, true); // E
        assert_eq!(e.utf8, "é");
        assert_eq!(kb.dead, None, "printable key consumes dead key");
        kb.dead = Some(KEY_dead_acute);
        kb.update_mods(4, 0, 0, 0); // Control
        assert!(kb.key_event(18, true).ctrl);
        assert_eq!(kb.dead, Some(KEY_dead_acute), "Ctrl chord must not consume dead key");
        kb.update_mods(0, 0, 0, 0);
        assert_eq!(kb.key_event(18, true).utf8, "é");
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
