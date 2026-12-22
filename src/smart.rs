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

pub fn classify(s: &str) -> TokenKind {
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("ftp://")
        || lower.starts_with("file://") || lower.starts_with("mailto:") || lower.starts_with("www.")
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
fn logical_flat(term: &Terminal, line: usize) -> Option<(Vec<char>, Vec<(usize, usize)>)> {
    let ((start, _), (end, _)) = logical_line_bounds(term, line)?;
    let mut chars = Vec::new();
    let mut map = Vec::new();
    for l in start..=end {
        let cells = term.line_cells(l)?;
        for (col, c) in cells.iter().enumerate() {
            if c.is_widecont() {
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
                if c.is_widecont() {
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

/// Whitespace-delimited word bounds around `col`.
pub fn word_range(term: &Terminal, line: usize, col: usize) -> Option<((usize, usize), (usize, usize))> {
    let cells = term.line_cells(line)?;
    if cells.is_empty() { return None; }
    let col = col.min(cells.len() - 1);
    let ch_at = |x: usize| -> char {
        let c = cells[x];
        if c.is_widecont() { ' ' } else { c.ch() }
    };
    if ch_at(col).is_whitespace() {
        return Some(((line, col), (line, col)));
    }
    let mut a = col;
    while a > 0 && !ch_at(a - 1).is_whitespace() {
        a -= 1;
    }
    let mut b = col;
    while b + 1 < cells.len() && !ch_at(b + 1).is_whitespace() {
        b += 1;
    }
    Some(((line, a), (line, b)))
}

/// Logical line bounds across soft wraps.
pub fn logical_line_bounds(term: &Terminal, line: usize) -> Option<((usize, usize), (usize, usize))> {
    if term.line_cells(line).is_none() { return None; }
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
    loop {
        let Some(cur) = term.line_cells(end) else { break };
        if cur.last().map(|c| c.is_wrapped()).unwrap_or(false) && term.line_cells(end + 1).is_some() {
            end += 1;
        } else {
            break;
        }
    }
    let cells = term.line_cells(end)?;
    let mut last = cells.len().saturating_sub(1);
    while last > 0 && cells[last].ch() == ' ' && !cells[last].is_wrapped() {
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
    if term.line_cells(line).is_none() { return None; }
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
        assert_eq!(classify("/usr/bin/wisp"), TokenKind::Path);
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
}
