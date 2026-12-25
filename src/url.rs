//! URL detection over the visible terminal view (including soft wraps).

use crate::term::Terminal;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UrlSpan {
    pub url: String,
    pub start: (usize, usize),
    pub end: (usize, usize),
}

const PREFIXES: [&str; 6] = ["https://", "http://", "ftp://", "file://", "mailto:", "www."];

fn is_delim(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>' | '|')
}

fn starts_with_ci(chars: &[char], at: usize, pat: &str) -> bool {
    for (offset, p) in pat.chars().enumerate() {
        let k = at + offset;
        if k >= chars.len() || chars[k].to_ascii_lowercase() != p {
            return false;
        }
    }
    true
}

fn scan_line(chars: &[char], map: &[(usize, usize)], out: &mut Vec<UrlSpan>) {
    let mut i = 0usize;
    while i < chars.len() {
        if i > 0 {
            let p = chars[i - 1];
            if p.is_alphanumeric() || matches!(p, '_' | '-' | '.' | '/' | ':' | '@') {
                i += 1;
                continue;
            }
        }
        let Some(pref) = PREFIXES.iter().find(|p| starts_with_ci(chars, i, p)) else {
            i += 1;
            continue;
        };
        let plen = pref.chars().count();
        let mut j = i + plen;
        while j < chars.len() && !is_delim(chars[j]) {
            j += 1;
        }
        loop {
            if j <= i + plen {
                break;
            }
            let c = chars[j - 1];
            if matches!(c, '.' | ',' | ';' | ':' | '!' | '?') {
                j -= 1;
                continue;
            }
            if matches!(c, ')' | ']' | '}') {
                let open = match c {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                let opens = chars[i..j].iter().filter(|&&x| x == open).count();
                let closes = chars[i..j].iter().filter(|&&x| x == c).count();
                if closes > opens {
                    j -= 1;
                    continue;
                }
            }
            break;
        }
        if j > i + plen {
            let url: String = chars[i..j].iter().collect();
            out.push(UrlSpan { url, start: map[i], end: map[j - 1] });

        }
        i = j.max(i + 1);
    }
}

/// Find URLs on the lines currently visible at `scroll_offset` (lines back from the live
/// bottom). Wrapped rows are joined before scanning. Returned positions are linear
/// history coordinates compatible with `Terminal::line_cells` and selection.
pub fn find_urls(term: &Terminal, scroll_offset: usize, rows: usize) -> Vec<UrlSpan> {
    let sb = term.scrollback.len() as isize;
    let off = (scroll_offset as isize).min(sb);
    let base = sb - off;
    let mut out = Vec::new();
    let mut chars: Vec<char> = Vec::new();
    let mut map: Vec<(usize, usize)> = Vec::new();
    for y in 0..rows {
        let line = base + y as isize;
        if line < 0 {
            continue;
        }
        let Some(cells) = term.line_cells(line as usize) else { break };
        for (col, cell) in cells.iter().enumerate() {
            if cell.is_widecont() {
                continue;
            }
            chars.push(cell.ch());
            map.push((line as usize, col));
        }
        let wrapped = cells.last().map(|c| c.is_wrapped()).unwrap_or(false);
        if !wrapped {
            scan_line(&chars, &map, &mut out);
            chars.clear();
            map.clear();
        }
    }
    if !chars.is_empty() {
        scan_line(&chars, &map, &mut out);
    }
    out
}

/// Find OSC 8 hyperlink runs on the visible view.
pub fn find_link_spans(term: &Terminal, scroll_offset: usize, rows: usize) -> Vec<UrlSpan> {
    let sb = term.scrollback.len() as isize;
    let off = (scroll_offset as isize).min(sb);
    let base = sb - off;
    let mut out = Vec::new();
    for y in 0..rows {
        let line = base + y as isize;
        if line < 0 {
            continue;
        }
        let Some(cells) = term.line_cells(line as usize) else { break };
        let mut x = 0usize;
        while x < cells.len() {
            let id = cells[x].link;
            if id == 0 {
                x += 1;
                continue;
            }
            let start = x;
            while x + 1 < cells.len() && cells[x + 1].link == id {
                x += 1;
            }
            if let Some(uri) = term.link_uris.get(id as usize - 1) {
                if !uri.is_empty() {
                    out.push(UrlSpan {
                        url: uri.clone(),
                        start: (line as usize, start),
                        end: (line as usize, x),
                    });
                }
            }
            x += 1;
        }
    }
    out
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
    fn finds_basic_urls_and_trims_punctuation() {
        let t = term_with(80, 4, "see https://example.com/a/b?x=1, and http://x.test.");
        let urls = find_urls(&t, 0, 4);
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0].url, "https://example.com/a/b?x=1");
        assert_eq!(urls[1].url, "http://x.test");
        assert_eq!(urls[0].start, (0, 4));
        assert_eq!(urls[0].end, (0, 30));
    }

    #[test]
    fn joins_soft_wrapped_url() {
        let t = term_with(20, 3, "https://example.com/very/long/path");
        let urls = find_urls(&t, 0, 3);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].url, "https://example.com/very/long/path");
        assert_eq!(urls[0].start, (0, 0));
        assert!(urls[0].end.0 > 0);
    }

    #[test]
    fn ignores_embedded_scheme_text() {
        let t = term_with(80, 2, "nothttps://foo.test and mailto:a@b.test");
        let urls = find_urls(&t, 0, 2);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].url, "mailto:a@b.test");
    }

    #[test]
    fn detects_www_without_scheme() {
        let t = term_with(80, 2, "visit www.example.com/path.");
        let urls = find_urls(&t, 0, 2);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0].url, "www.example.com/path");
    }
}
