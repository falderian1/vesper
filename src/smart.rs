//! Smart token detection and logical-line / paragraph bounds for selection.

use crate::term::Terminal;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TokenKind {
    Url,
    Path,
    FilePos,
    Email,
    Hash,
    Uuid,
    Ip,
    Number,
    Flag,
    Word,
}

#[derive(Clone, Debug)]
pub struct SmartToken {
    pub text: String,
    pub kind: TokenKind,
    pub start_col: usize,
    pub end_col: usize,
    pub start_line: usize,
    pub end_line: usize,
}

fn is_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '"' | '\'' | '`' | '|' | ';' | ',')
}

fn is_broad_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`' | '|' | ';')
}

fn is_email(s: &str) -> bool {
    let Some((user, host)) = s.split_once('@') else { return false };
    !user.is_empty() && !host.is_empty() && host.contains('.') && !host.starts_with('.') && !host.ends_with('.')
}

fn is_ip(s: &str) -> bool {
    let host = s.split_once(':').map(|(h, p)| {
        if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) { h } else { s }
    }).unwrap_or(s);
    let parts: Vec<&str> = host.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| !p.is_empty() && p.len() <= 3 && p.parse::<u16>().map(|n| n <= 255).unwrap_or(false))
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 { return false; }
    for (i, &c) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if c != b'-' { return false; }
        } else if !c.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn is_hash(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
        && s.bytes().any(|b| b.is_ascii_alphabetic())
}

fn is_number(s: &str) -> bool {
    let t = s.trim_start_matches(['-', '+']);
    if t.is_empty() { return false; }
    if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit());
    }
    t.chars().all(|c| c.is_ascii_digit() || c == '.' || c == '_') && t.chars().any(|c| c.is_ascii_digit())
}

fn path_like(s: &str) -> bool {
    !s.is_empty() && (s.contains('/') || s.starts_with('~') || s.contains('.'))
}

fn split_num(s: &str) -> Option<(&str, u32)> {
    let i = s.rfind(':')?;
    let n = s[i + 1..].parse::<u32>().ok()?;
    if i == 0 { return None; }
    Some((&s[..i], n))
}

/// Parse `path:line` or `path:line:col`.
pub fn parse_file_pos(s: &str) -> Option<(String, u32, Option<u32>)> {
    let (rest, n1) = split_num(s)?;
    if let Some((path, line)) = split_num(rest) {
        if path_like(path) {
            return Some((path.to_string(), line, Some(n1)));
        }
    }
    if path_like(rest) {
        return Some((rest.to_string(), n1, None));
    }
    None
}

/// Return the lower-case URI scheme if `s` starts with one.
pub fn scheme_of(s: &str) -> Option<String> {
    let i = s.find(':')?;
    if i == 0 { return None; }
    let scheme = &s[..i];
    let mut chars = scheme.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() { return None; }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    Some(scheme.to_ascii_lowercase())
}

/// Scheme allowlist for opening targets with xdg-open. Plain local paths
/// (no scheme) are allowed; risky URI schemes are rejected.
pub fn target_allowed(target: &str) -> bool {
    match scheme_of(target.trim()) {
        None => true,
        Some(s) => matches!(s.as_str(), "http" | "https" | "mailto" | "ftp"),
    }
}

pub fn classify(s: &str) -> TokenKind {
    let lower = s.to_ascii_lowercase();
    let risky_scheme = matches!(
        scheme_of(&lower).as_deref(),
        Some("javascript" | "data" | "ssh" | "tel" | "about" | "blob" | "vbscript")
    );
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("ftp://")
        || lower.starts_with("file://") || lower.starts_with("mailto:") || lower.starts_with("www.")
        || risky_scheme
    {
        TokenKind::Url
    } else if is_ip(s) {
        TokenKind::Ip
    } else if parse_file_pos(s).is_some() {
        TokenKind::FilePos
    } else if lower.contains('/') || lower.starts_with('~') {
        TokenKind::Path
    } else if is_email(s) {
        TokenKind::Email
    } else if is_uuid(s) {
        TokenKind::Uuid
    } else if is_hash(s) {
        TokenKind::Hash
    } else if s.starts_with('-') && s.len() > 1 && !is_number(s) {
        TokenKind::Flag
    } else if is_number(s) {
        TokenKind::Number
    } else {
        TokenKind::Word
    }
}

/// Target URL/path for xdg-open.
pub fn open_target(token: &str, kind: TokenKind) -> String {
    match kind {
        TokenKind::Url if token.to_ascii_lowercase().starts_with("www.") => format!("https://{}", token),
        TokenKind::Email if !token.to_ascii_lowercase().starts_with("mailto:") => format!("mailto:{}", token),
        TokenKind::FilePos => parse_file_pos(token).map(|(p, _, _)| p).unwrap_or_else(|| token.to_string()),
        _ => token.to_string(),
    }
}

/// Build the flattened, soft-wrap-joined characters of the logical line
/// containing `line`, together with each character's (line, col) position.
type FlatLine = (Vec<char>, Vec<(usize, usize)>);
fn logical_flat(term: &Terminal, line: usize) -> Option<FlatLine> {
    let ((start, _), (end, _)) = logical_line_bounds(term, line)?;
    let mut chars = Vec::new();
    let mut map = Vec::new();
    for l in start..=end {
        let cells = term.line_cells(l)?;
        for (col, c) in cells.iter().enumerate() {
            if c.is_widecont() || c.is_pad() {
                continue;
            }
            chars.push(c.ch());
            map.push((l, col));
        }
    }
    Some((chars, map))
}

/// Case-insensitive text matches over scrollback + screen (start pos, end pos).
/// Uses Unicode lowercase folding, joins soft-wrapped rows, and maps matches
/// back to real cell columns (wide continuation cells are skipped).
#[cfg(test)]
pub fn find_matches(term: &Terminal, query: &str) -> Vec<((usize, usize), (usize, usize))> {
    let qv: Vec<char> = query.to_lowercase().chars().collect();
    if qv.is_empty() { return Vec::new(); }
    let sb = term.scrollback.len();
    let total = sb + term.rows();
    let mut out = Vec::new();
    let mut line = 0usize;
    let mut folded: Vec<char> = Vec::new();
    let mut map: Vec<(usize, usize)> = Vec::new();
    while line < total {
        let Some(((sl, _), (el, _))) = logical_line_bounds(term, line) else { break };
        folded.clear();
        map.clear();
        for l in sl..=el {
            let Some(cells) = term.line_cells(l) else { break };
            for (col, c) in cells.iter().enumerate() {
                if c.is_widecont() || c.is_pad() {
                    continue;
                }
                for lc in c.ch().to_lowercase() {
                    folded.push(lc);
                    map.push((l, col));
                }
            }
        }
        if folded.len() >= qv.len() {
            let mut i = 0;
            while i + qv.len() <= folded.len() {
                if folded[i..i + qv.len()] == qv[..] {
                    let start = map[i];
                    let end = map[i + qv.len() - 1];
                    out.push((start, end));
                }
                i += 1;
            }
        }
        line = el + 1;
    }
    out
}

/// Search with options: case sensitivity, whole-word, POSIX ERE regex (libc).
/// Literal mode joins soft-wrapped logical lines like `find_matches`.
pub fn find_matches_opts(
    term: &Terminal,
    query: &str,
    case_sensitive: bool,
    whole_word: bool,
    regex: bool,
) -> Vec<((usize, usize), (usize, usize))> {
    if query.is_empty() {
        return Vec::new();
    }
    if regex {
        return find_regex_matches(term, query, case_sensitive, whole_word);
    }
    let qv: Vec<char> = if case_sensitive {
        query.chars().collect()
    } else {
        query.to_lowercase().chars().collect()
    };
    if qv.is_empty() {
        return Vec::new();
    }
    let sb = term.scrollback.len();
    let total = sb + term.rows();
    let mut out = Vec::new();
    let mut line = 0usize;
    let mut chars: Vec<char> = Vec::new();
    let mut map: Vec<(usize, usize)> = Vec::new();
    while line < total {
        let Some(((sl, _), (el, _))) = logical_line_bounds(term, line) else { break };
        chars.clear();
        map.clear();
        for l in sl..=el {
            let Some(cells) = term.line_cells(l) else { break };
            for (col, c) in cells.iter().enumerate() {
                if c.is_widecont() || c.is_pad() {
                    continue;
                }
                chars.push(c.ch());
                map.push((l, col));
            }
        }
        let hay: Vec<char> = if case_sensitive {
            chars.clone()
        } else {
            chars.iter().flat_map(|c| c.to_lowercase()).collect()
        };
        // Lowercasing can expand a char; fall back to 1:1 map when lengths differ.
        let map1: Vec<(usize, usize)> = if hay.len() == map.len() {
            map.clone()
        } else {
            chars
                .iter()
                .zip(map.iter())
                .flat_map(|(c, m)| std::iter::repeat(*m).take(c.to_lowercase().count()))
                .collect()
        };
        if hay.len() >= qv.len() {
            let mut i = 0;
            while i + qv.len() <= hay.len() {
                if hay[i..i + qv.len()] == qv[..] {
                    let word_ok = !whole_word
                        || ((i == 0 || !chars.get(i - 1).map(|c| is_word_char(*c)).unwrap_or(false))
                            && (i + qv.len() >= chars.len()
                                || !is_word_char(chars[i + qv.len()])));
                    if word_ok {
                        out.push((map1[i], map1[i + qv.len() - 1]));
                    }
                }
                i += 1;
            }
        }
        line = el + 1;
    }
    out
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Return the POSIX ERE compile error message for `query`, if invalid.
pub fn regex_error(query: &str) -> Option<String> {
    let pat = match std::ffi::CString::new(query) {
        Ok(p) => p,
        Err(_) => return Some("pattern contains NUL".into()),
    };
    let mut re: libc::regex_t = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::regcomp(&mut re, pat.as_ptr(), libc::REG_EXTENDED) };
    if rc == 0 {
        unsafe { libc::regfree(&mut re); }
        return None;
    }
    let mut buf = [0u8; 256];
    let n = unsafe {
        libc::regerror(rc, &re, buf.as_mut_ptr() as *mut libc::c_char, buf.len())
    };
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let msg = if n > 1 {
        String::from_utf8_lossy(&buf[..end]).trim().to_string()
    } else {
        String::new()
    };
    Some(if msg.is_empty() { "invalid regular expression".into() } else { msg })
}

fn find_regex_matches(
    term: &Terminal,
    query: &str,
    case_sensitive: bool,
    whole_word: bool,
) -> Vec<((usize, usize), (usize, usize))> {
    let pat = match std::ffi::CString::new(query) {
        Ok(p) => p,
        Err(_) => return Vec::new(),
    };
    let mut re: libc::regex_t = unsafe { std::mem::zeroed() };
    let flags = libc::REG_EXTENDED | if case_sensitive { 0 } else { libc::REG_ICASE };
    if unsafe { libc::regcomp(&mut re, pat.as_ptr(), flags) } != 0 {
        return Vec::new();
    }
    let sb = term.scrollback.len();
    let total = sb + term.rows();
    let mut out = Vec::new();
    let mut line = 0usize;
    while line < total {
        let Some(((sl, _), (el, _))) = logical_line_bounds(term, line) else { break };
        let mut chars: Vec<char> = Vec::new();
        let mut map: Vec<(usize, usize)> = Vec::new();
        for l in sl..=el {
            let Some(cells) = term.line_cells(l) else { break };
            for (col, c) in cells.iter().enumerate() {
                if c.is_widecont() || c.is_pad() {
                    continue;
                }
                chars.push(c.ch());
                map.push((l, col));
            }
        }
        let text: String = chars.iter().collect();
        if let Ok(cstr) = std::ffi::CString::new(text.as_str()) {
            let base = cstr.as_ptr();
            let mut offset = 0i32; // byte offset into cstr
            let total_bytes = text.len() as i32;
            while offset <= total_bytes {
                let mut pm: [libc::regmatch_t; 1] = unsafe { std::mem::zeroed() };
                let rc = unsafe { libc::regexec(&re, base.add(offset as usize), 1, pm.as_mut_ptr(), 0) };
                if rc != 0 {
                    break;
                }
                let ms = offset + pm[0].rm_so;
                let me = offset + pm[0].rm_eo;
                if me < ms || ms < 0 {
                    break;
                }
                let char_idx = |byte: i32| text[..(byte.max(0) as usize).min(text.len())].chars().count();
                let (cs, ce) = (char_idx(ms), char_idx(me));
                if cs < ce && ce <= map.len() {
                    let word_ok = !whole_word
                        || ((cs == 0 || !is_word_char(chars[cs - 1]))
                            && (ce >= chars.len() || !is_word_char(chars[ce])));
                    if word_ok {
                        out.push((map[cs], map[ce - 1]));
                    }
                }
                if me > ms {
                    offset = me;
                } else {
                    // Empty match: advance one char (or stop at end).
                    let next = char_idx(ms) + 1;
                    if next > chars.len() {
                        break;
                    }
                    offset = text.char_indices().nth(next).map(|(b, _)| b as i32).unwrap_or(total_bytes + 1);
                }
            }
        }
        line = el + 1;
    }
    unsafe { libc::regfree(&mut re) };
    out
}

/// Expand a smart token around `col` on the logical line (across soft wraps).
pub fn token_at(term: &Terminal, line: usize, col: usize) -> Option<SmartToken> {
    let (chars, map) = logical_flat(term, line)?;
    if chars.is_empty() || map.is_empty() {
        return None;
    }
    // Locate the flat index matching the requested cell, backing up to a wide lead.
    let mut idx = map.iter().position(|&(l, c)| l == line && c >= col).unwrap_or(chars.len() - 1);
    if idx >= chars.len() {
        idx = chars.len() - 1;
    }
    if is_delim(chars[idx]) && !matches!(chars[idx], '(' | ')' | '[' | ']' | '{' | '}') {
        return Some(SmartToken {
            text: chars[idx].to_string(),
            kind: TokenKind::Word,
            start_col: map[idx].1,
            end_col: map[idx].1,
            start_line: map[idx].0,
            end_line: map[idx].0,
        });
    }
    // Try a broad scan first so URLs containing balanced (), [], {} stay intact.
    let mut ba = idx;
    while ba > 0 && !is_broad_delim(chars[ba - 1]) {
        ba -= 1;
    }
    let mut bb = idx;
    while bb + 1 < chars.len() && !is_broad_delim(chars[bb + 1]) {
        bb += 1;
    }
    // Strip wrapping opening brackets/quotes from the broad candidate.
    while ba <= bb && matches!(chars[ba], '(' | '[' | '{' | '<' | '"' | '\'' | '`') {
        ba += 1;
    }
    while bb >= ba && matches!(chars[bb], '"' | '\'' | '`' | '<' | '>') {
        bb -= 1;
    }
    let broad: String = if ba <= bb { chars[ba..=bb].iter().collect() } else { String::new() };
    let broad_is_url = {
        let lower = broad.to_ascii_lowercase();
        lower.starts_with("www.")
            || scheme_of(&lower).map(|sc| sc != "file" || lower.starts_with("file://")).unwrap_or(false)
                && (matches!(scheme_of(&lower).as_deref(),
                    Some("http" | "https" | "ftp" | "mailto" | "file" | "javascript" | "data" | "ssh"
                        | "tel" | "about" | "blob" | "vbscript"))
                    || lower.contains("://"))
    };
    let (a, b) = if broad_is_url && ba <= bb && idx >= ba && idx <= bb {
        let (mut a, mut b) = (ba, bb);
        loop {
            if b <= a { break; }
            let c = chars[b];
            if matches!(c, '.' | ',' | ':' | ';' | '!' | '?') {
                b -= 1;
                continue;
            }
            let paired = match c {
                ')' => Some('('),
                ']' => Some('['),
                '}' => Some('{'),
                _ => None,
            };
            if let Some(open) = paired {
                let closes = chars[a..=b].iter().filter(|&&x| x == c).count();
                let opens = chars[a..=b].iter().filter(|&&x| x == open).count();
                if closes > opens {
                    b -= 1;
                    continue;
                }
            }
            break;
        }
        while a <= b && matches!(chars[a], '(' | '[' | '{') {
            a += 1;
        }
        (a, b)
    } else {
        if is_delim(chars[idx]) {
            return Some(SmartToken {
                text: chars[idx].to_string(),
                kind: TokenKind::Word,
                start_col: map[idx].1,
                end_col: map[idx].1,
                start_line: map[idx].0,
                end_line: map[idx].0,
            });
        }
        let mut a = idx;
        while a > 0 && !is_delim(chars[a - 1]) {
            a -= 1;
        }
        let mut b = idx;
        while b + 1 < chars.len() && !is_delim(chars[b + 1]) {
            b += 1;
        }
        while b > a && matches!(chars[b], '.' | ':' | '!' | '?') {
            b -= 1;
        }
        (a, b)
    };
    let text: String = chars[a..=b].iter().collect();
    let kind = classify(&text);
    Some(SmartToken {
        text,
        kind,
        start_col: map[a].1,
        end_col: map[b].1,
        start_line: map[a].0,
        end_line: map[b].0,
    })
}

/// Whitespace-delimited word bounds around `col`, across soft wraps.
pub fn word_range(term: &Terminal, line: usize, col: usize) -> Option<((usize, usize), (usize, usize))> {
    let cells = term.line_cells(line)?;
    if cells.is_empty() { return None; }
    let col = col.min(cells.len() - 1);
    let (chars, map) = logical_flat(term, line)?;
    if chars.is_empty() || map.is_empty() {
        return Some(((line, col), (line, col)));
    }
    let mut idx = map
        .iter()
        .position(|&(l, c)| l == line && c >= col)
        .unwrap_or(chars.len() - 1);
    if idx >= chars.len() {
        idx = chars.len() - 1;
    }
    if chars[idx].is_whitespace() {
        return Some((map[idx], map[idx]));
    }
    let mut a = idx;
    while a > 0 && !chars[a - 1].is_whitespace() {
        a -= 1;
    }
    let mut b = idx;
    while b + 1 < chars.len() && !chars[b + 1].is_whitespace() {
        b += 1;
    }
    Some((map[a], map[b]))
}

/// Logical line bounds across soft wraps.
pub fn logical_line_bounds(term: &Terminal, line: usize) -> Option<((usize, usize), (usize, usize))> {
    term.line_cells(line)?;
    let mut start = line;
    while start > 0 {
        let Some(prev) = term.line_cells(start - 1) else { break };
        if prev.last().map(|c| c.is_wrapped()).unwrap_or(false) {
            start -= 1;
        } else {
            break;
        }
    }
    let mut end = line;
    while let Some(cur) = term.line_cells(end) {
        if cur.last().map(|c| c.is_wrapped()).unwrap_or(false) && term.line_cells(end + 1).is_some() {
            end += 1;
        } else {
            break;
        }
    }
    let cells = term.line_cells(end)?;
    let mut last = cells.len().saturating_sub(1);
    while last > 0 && (cells[last].is_pad() || (cells[last].ch() == ' ' && !cells[last].is_wrapped())) {
        last -= 1;
    }
    Some(((start, 0), (end, last)))
}

fn is_blank(term: &Terminal, line: usize) -> bool {
    match term.line_cells(line) {
        Some(cells) => cells.iter().all(|c| c.ch().is_whitespace()),
        None => true,
    }
}

/// Paragraph bounds: consecutive non-blank lines around `line`.
pub fn paragraph_bounds(term: &Terminal, line: usize) -> Option<((usize, usize), (usize, usize))> {
    term.line_cells(line)?;
    if is_blank(term, line) {
        return Some(((line, 0), (line, 0)));
    }
    let mut start = line;
    while start > 0 && !is_blank(term, start - 1) {
        start -= 1;
    }
    let mut end = line;
    while !is_blank(term, end + 1) {
        end += 1;
    }
    let cells = term.line_cells(end)?;
    let mut last = cells.len().saturating_sub(1);
    while last > 0 && cells[last].ch() == ' ' {
        last -= 1;
    }
    Some(((start, 0), (end, last)))
}

fn copy_cell_at(term: &Terminal, line: usize, col: usize) -> Option<crate::term::Cell> {
    let cells = term.line_cells(line)?;
    cells.get(col).copied()
}

fn copy_class(c: crate::term::Cell) -> u8 {
    let ch = c.ch();
    if ch.is_whitespace() {
        0
    } else if ch.is_alphanumeric() || ch == '_' {
        1
    } else {
        2
    }
}

fn copy_step_right(term: &Terminal, line: usize, col: usize) -> Option<(usize, usize)> {
    let total = term.scrollback.len() + term.rows();
    let mut l = line;
    let mut c = col + 1;
    loop {
        if l >= total {
            return None;
        }
        let cells = term.line_cells(l)?;
        while c < cells.len() && cells[c].is_widecont() {
            c += 1;
        }
        if c < cells.len() {
            return Some((l, c));
        }
        l += 1;
        c = 0;
    }
}

fn copy_step_left(term: &Terminal, line: usize, col: usize) -> Option<(usize, usize)> {
    let mut l = line;
    let mut c = col;
    loop {
        if c == 0 {
            if l == 0 {
                return None;
            }
            l -= 1;
            c = term.line_cells(l)?.len();
            continue;
        }
        c -= 1;
        let cells = term.line_cells(l)?;
        if c < cells.len() && cells[c].is_widecont() && c > 0 {
            c -= 1;
        }
        return Some((l, c));
    }
}

/// First non-blank cell column on a row, or 0 for an all-blank row.
pub fn line_first_nonblank(term: &Terminal, line: usize) -> usize {
    let Some(cells) = term.line_cells(line) else { return 0 };
    cells
        .iter()
        .position(|c| !c.is_widecont() && !c.ch().is_whitespace())
        .unwrap_or(0)
}

/// Next word start (vi `w`).
pub fn word_next(term: &Terminal, line: usize, col: usize) -> (usize, usize) {
    let Some(first) = copy_cell_at(term, line, col) else { return (line, col) };
    let mut cls = copy_class(first);
    let mut cur = (line, col);
    while let Some(next) = copy_step_right(term, cur.0, cur.1) {
        cur = next;
        if let Some(cell) = copy_cell_at(term, cur.0, cur.1) {
            let ncls = copy_class(cell);
            if cls == 0 {
                if ncls != 0 {
                    return cur;
                }
            } else if ncls == 0 {
                cls = 0;
            } else if ncls != cls {
                return cur;
            }
        }
    }
    cur
}

/// Previous word start (vi `b`).
pub fn word_prev(term: &Terminal, line: usize, col: usize) -> (usize, usize) {
    let Some(mut cur) = copy_step_left(term, line, col) else { return (line, col) };
    while copy_cell_at(term, cur.0, cur.1).map(|c| copy_class(c) == 0).unwrap_or(true) {
        let Some(prev) = copy_step_left(term, cur.0, cur.1) else { return cur };
        cur = prev;
    }
    let cls = copy_cell_at(term, cur.0, cur.1).map(copy_class).unwrap_or(0);
    while let Some(prev) = copy_step_left(term, cur.0, cur.1) {
        if copy_cell_at(term, prev.0, prev.1).map(copy_class) == Some(cls) {
            cur = prev;
        } else {
            break;
        }
    }
    cur
}

/// End of the current/next word (vi `e`).
pub fn word_end(term: &Terminal, line: usize, col: usize) -> (usize, usize) {
    let Some(mut cur) = copy_step_right(term, line, col) else { return (line, col) };
    while copy_cell_at(term, cur.0, cur.1).map(|c| copy_class(c) == 0).unwrap_or(false) {
        let Some(next) = copy_step_right(term, cur.0, cur.1) else { return cur };
        cur = next;
    }
    let cls = copy_cell_at(term, cur.0, cur.1).map(copy_class).unwrap_or(0);
    while let Some(next) = copy_step_right(term, cur.0, cur.1) {
        if copy_cell_at(term, next.0, next.1).map(copy_class) == Some(cls) {
            cur = next;
        } else {
            break;
        }
    }
    cur
}

#[cfg(test)]
mod tests {
    use super::*;
    use vte::Parser;

    fn term_with(cols: usize, rows: usize, text: &str) -> Terminal {
        let mut t = Terminal::new(cols, rows, 4096);
        let mut p = Parser::new();
        t.feed(&mut p, text.as_bytes());
        t
    }

    #[test]
    fn classifies_tokens() {
        assert_eq!(classify("https://example.com/a"), TokenKind::Url);
        assert_eq!(classify("src/render.rs:42:5"), TokenKind::FilePos);
        assert_eq!(classify("/usr/bin/vesper"), TokenKind::Path);
        assert_eq!(classify("a@b.test"), TokenKind::Email);
        assert_eq!(classify("deadbeef1234"), TokenKind::Hash);
        assert_eq!(classify("550e8400-e29b-41d4-a716-446655440000"), TokenKind::Uuid);
        assert_eq!(classify("127.0.0.1:8080"), TokenKind::Ip);
        assert_eq!(classify("--release"), TokenKind::Flag);
        assert_eq!(classify("12345"), TokenKind::Number);
        let (p, l, c) = parse_file_pos("src/main.rs:12:3").unwrap();
        assert_eq!((p.as_str(), l, c), ("src/main.rs", 12, Some(3)));
    }

    #[test]
    fn token_at_keeps_balanced_parens_and_risky_schemes() {
        let t = term_with(120, 2, "see https://en.wikipedia.org/wiki/Foo_(bar) ok");
        let tok = token_at(&t, 0, 30).unwrap();
        assert_eq!(tok.kind, TokenKind::Url);
        assert_eq!(tok.text, "https://en.wikipedia.org/wiki/Foo_(bar)");
        let tok = token_at(&t, 0, 40).unwrap();
        assert_eq!(tok.text, "https://en.wikipedia.org/wiki/Foo_(bar)");

        let t = term_with(80, 2, "(https://example.com/a_(b)) tail");
        let tok = token_at(&t, 0, 12).unwrap();
        assert_eq!(tok.text, "https://example.com/a_(b)");

        let t = term_with(80, 2, "x javascript:alert(1) and file:///etc/passwd ssh://h/x");
        let tok = token_at(&t, 0, 5).unwrap();
        assert!(!target_allowed(&open_target(&tok.text, tok.kind)));
        let tok = token_at(&t, 0, 30).unwrap();
        assert!(!target_allowed(&open_target(&tok.text, tok.kind)));
        let tok = token_at(&t, 0, 52).unwrap();
        assert!(!target_allowed(&open_target(&tok.text, tok.kind)));
        assert!(target_allowed("https://example.com/ok"));
        assert!(target_allowed("http://example.com/ok?x=1"));

        let mut t = term_with(16, 2, "");
        t.feed(&mut vte::Parser::new(), "https://example.com/very/long/path/(x)".as_bytes());
        let tok = token_at(&t, 0, 5).unwrap();
        assert!(tok.text.ends_with("(x)"), "tok={}", tok.text);
    }

    #[test]
    fn token_at_trims_punctuation() {
        let t = term_with(80, 2, "see (https://example.com/x), ok");
        let tok = token_at(&t, 0, 8).unwrap();
        assert_eq!(tok.kind, TokenKind::Url);
        assert_eq!(tok.text, "https://example.com/x");
    }

    #[test]
    fn logical_line_spans_wrap() {
        let t = term_with(10, 3, "abcdefghijk");
        let ((sl, _), (el, _)) = logical_line_bounds(&t, 0).unwrap();
        assert_eq!((sl, el), (0, 1));
    }

    #[test]
    fn paragraph_bounds_stop_at_blank() {
        let t = term_with(20, 5, "one\r\ntwo\r\n\r\nthree");
        let ((s, _), (e, _)) = paragraph_bounds(&t, 0).unwrap();
        assert_eq!((s, e), (0, 1));
        let ((s, _), (e, _)) = paragraph_bounds(&t, 3).unwrap();
        assert_eq!((s, e), (3, 3));
    }

    #[test]
    fn search_options_case_word_regex() {
        let t = term_with(30, 3, "Foo foo_bar foo\r\nFOO");
        assert_eq!(find_matches_opts(&t, "foo", true, false, false).len(), 2);
        assert_eq!(find_matches_opts(&t, "foo", false, true, false).len(), 3);
        assert_eq!(find_matches_opts(&t, "f[o]+", false, false, true).len(), 4);
        assert_eq!(find_matches_opts(&t, "f[o]+", true, false, true).len(), 2);
        assert!(find_matches_opts(&t, "[", false, false, true).is_empty());
    }

    #[test]
    fn regex_error_reports_bad_patterns() {
        assert!(regex_error("f[o]+").is_none());
        assert!(regex_error("[").is_some());
        assert!(regex_error("a(").is_some());
    }

    #[test]
    fn finds_text_matches_case_insensitive() {
        let t = term_with(40, 3, "Hello world hello\r\nHELLO again");
        let m = find_matches(&t, "hello");
        assert_eq!(m.len(), 3);
        assert_eq!(m[0], ((0, 0), (0, 4)));
        assert_eq!(m[1], ((0, 12), (0, 16)));
        assert_eq!(m[2].0 .0, 1);
        assert!(find_matches(&t, "").is_empty());
    }

    #[test]
    fn search_joins_wraps_and_maps_wide_unicode() {
        let t = term_with(10, 3, "界abc");
        let m = find_matches(&t, "abc");
        assert_eq!(m, vec![((0, 2), (0, 4))]);
        let m = find_matches(&t, "界a");
        assert_eq!(m, vec![((0, 0), (0, 2))]);

        let t = term_with(4, 3, "привет");
        let m = find_matches(&t, "привет");
        assert_eq!(m, vec![((0, 0), (1, 1))]);
        let m = find_matches(&t, "ПРИВ");
        assert_eq!(m, vec![((0, 0), (0, 3))]);

        let t = term_with(8, 3, "abcdefghijkl");
        let tok = token_at(&t, 0, 3).unwrap();
        assert_eq!(tok.text, "abcdefghijkl");
        assert_eq!((tok.start_line, tok.start_col, tok.end_line, tok.end_col), (0, 0, 1, 3));
    }

    #[test]
    fn copy_word_motions_and_first_nonblank() {
        let t = term_with(24, 3, "  foo.bar baz\r\nnext line");
        assert_eq!(line_first_nonblank(&t, 0), 2);
        assert_eq!(word_next(&t, 0, 2), (0, 5)); // foo -> .bar
        assert_eq!(word_next(&t, 0, 5), (0, 6)); // . -> bar
        assert_eq!(word_next(&t, 0, 6), (0, 10)); // bar -> baz
        assert_eq!(word_next(&t, 0, 10), (1, 0)); // baz -> next line
        assert_eq!(word_prev(&t, 1, 0), (0, 10)); // back to baz
        assert_eq!(word_prev(&t, 0, 10), (0, 6));
        assert_eq!(word_end(&t, 0, 6), (0, 8)); // end of bar
        assert_eq!(word_end(&t, 0, 2), (0, 4)); // end of foo
    }
}
