//! Font loading (mmap, lazy faces) and glyph rasterization via ab_glyph.

use ab_glyph::{Font, FontRef, GlyphId, PxScale, ScaleFont, point};
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::ptr;

pub const STYLE_REGULAR: u8 = 0;
pub const STYLE_BOLD: u8 = 1;
pub const STYLE_ITALIC: u8 = 2;
pub const STYLE_BOLD_ITALIC: u8 = 3;
pub const MIN_FONT_PX: f32 = 6.0;
pub const MAX_FONT_PX: f32 = 96.0;

struct Mapping {
    ptr: *mut libc::c_void,
    len: usize,
}

impl Mapping {
    fn open(path: &str) -> Option<Mapping> {
        let f = File::open(path).ok()?;
        let len = f.metadata().ok()?.len() as usize;
        if len == 0 {
            return None;
        }
        let ptr = unsafe {
            libc::mmap(ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, f.as_raw_fd(), 0)
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        Some(Mapping { ptr, len })
    }
    fn slice(&self) -> &'static [u8] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr, self.len);
        }
    }
}

struct Face {
    // font must be dropped before the mapping it borrows from.
    font: FontRef<'static>,
    _map: Mapping,
}

#[derive(Clone)]
pub struct RasterGlyph {
    pub w: usize,
    pub h: usize,
    pub left: i32,
    pub top: i32, // relative to baseline, negative is above
    pub cov: Vec<u8>,
}

impl RasterGlyph {
    pub fn empty() -> RasterGlyph {
        RasterGlyph { w: 0, h: 0, left: 0, top: 0, cov: Vec::new() }
    }
}

pub struct FontSet {
    pub px: f32,     // logical ab_glyph pixel height
    pub dpi: f32,    // output scale factor
    pub cell_w: usize,
    pub cell_h: usize,
    pub baseline: i32,
    paths: [Option<String>; 4],
    faces: [Option<Face>; 4],
    synth: [(bool, bool); 4],
    fallback_paths: Vec<String>,
    fallback_faces: Vec<Option<Face>>,
    cache: HashMap<(u8, u16), RasterGlyph>,
}

impl FontSet {
    #[cfg(test)]
    pub fn new(px: f32, dpi: f32, font: Option<&str>) -> Option<FontSet> {
        Self::new_styled(px, dpi, font, None, None, None)
    }

    pub fn new_styled(
        px: f32,
        dpi: f32,
        font: Option<&str>,
        bold: Option<&str>,
        italic: Option<&str>,
        bold_italic: Option<&str>,
    ) -> Option<FontSet> {
        let paths = resolve_paths(font, bold, italic, bold_italic);
        if paths[0].is_none() {
            return None;
        }
        let fallback_paths = resolve_fallbacks(&paths);
        let fallback_faces: Vec<Option<Face>> = (0..fallback_paths.len()).map(|_| None).collect();
        let mut fs = FontSet {
            px,
            dpi,
            cell_w: 1,
            cell_h: 1,
            baseline: 1,
            paths,
            faces: [None, None, None, None],
            synth: [(false, false); 4],
            fallback_paths,
            fallback_faces,
            cache: HashMap::new(),
        };
        if fs.ensure_face(STYLE_REGULAR).is_none() {
            if let Some(custom) = font.filter(|s| !s.is_empty()) {
                eprintln!("wisp: font: cannot load configured font `{}`; falling back to default search", custom);
                fs.paths = resolve_paths(None, None, None, None);
                if fs.paths[0].is_none() {
                    return None;
                }
                fs.faces = [None, None, None, None];
                fs.synth = [(false, false); 4];
                fs.cache.clear();
                fs.fallback_paths = resolve_fallbacks(&fs.paths);
                fs.fallback_faces = (0..fs.fallback_paths.len()).map(|_| None).collect();
                if fs.ensure_face(STYLE_REGULAR).is_none() {
                    return None;
                }
            } else {
                return None;
            }
        }
        fs.compute_metrics();
        Some(fs)
    }

    /// Whether the requested style is being synthesized (bold, italic).
    pub fn synthetic(&self, style: u8) -> (bool, bool) {
        self.synth.get(style as usize).copied().unwrap_or((false, false))
    }

    pub fn set_size(&mut self, px: f32, dpi: f32) {
        self.px = px.clamp(MIN_FONT_PX, MAX_FONT_PX);
        self.dpi = dpi;
        self.cache.clear();
        self.compute_metrics();
    }

    pub fn effective_px(&self) -> f32 {
        self.px * self.dpi
    }

    fn compute_metrics(&mut self) {
        let Some(face) = self.faces[STYLE_REGULAR as usize].as_ref() else { return };
        let scale = PxScale::from(self.effective_px());
        let scaled = face.font.as_scaled(scale);
        let ascent = scaled.ascent();
        let descent = scaled.descent();
        let line_gap = scaled.line_gap().max(0.0);
        let total = ascent - descent + line_gap;
        self.cell_h = total.ceil().max(1.0) as usize;
        // Center the text block vertically inside the rounded cell.
        self.baseline = (ascent + (self.cell_h as f32 - total) / 2.0).round() as i32;
        let mut adv = scaled.h_advance(scaled.glyph_id('M'));
        for probe in ['W', '@', '0'] {
            let a = scaled.h_advance(scaled.glyph_id(probe));
            if a > adv {
                adv = a;
            }
        }
        self.cell_w = adv.round().max(1.0) as usize;
    }

    fn ensure_face(&mut self, style: u8) -> Option<u8> {
        let style = style as usize;
        if self.faces[style].is_some() {
            return Some(style as u8);
        }
        // Resolve fallbacks: bold/italic missing -> regular.
        let mut candidates: [usize; 4] = [style, STYLE_REGULAR as usize, style, style];
        if style == STYLE_BOLD_ITALIC as usize {
            candidates = [style, STYLE_BOLD as usize, STYLE_ITALIC as usize, STYLE_REGULAR as usize];
        }
        for &s in &candidates {
            if self.faces[s].is_some() {
                self.record_synth(style as u8, s as u8);
                return Some(s as u8);
            }
            let Some(path) = self.paths[s].as_deref() else { continue };
            let Some(map) = Mapping::open(path) else { continue };
            let bytes = map.slice();
            let Ok(font) = FontRef::try_from_slice(bytes) else { continue };
            self.faces[s] = Some(Face { font, _map: map });
            self.record_synth(style as u8, s as u8);
            return Some(s as u8);
        }
        None
    }

    fn record_synth(&mut self, requested: u8, resolved: u8) {
        let want = |s: u8| (s == STYLE_BOLD || s == STYLE_BOLD_ITALIC, s == STYLE_ITALIC || s == STYLE_BOLD_ITALIC);
        let (wb, wi) = want(requested);
        let (rb, ri) = want(resolved);
        let mut synth = (wb && !rb, wi && !ri);
        // Bold-italic can also be composed from a bold fallback + synthetic italic.
        if requested == STYLE_BOLD_ITALIC && resolved == STYLE_BOLD {
            synth = (false, true);
        }
        self.synth[requested as usize] = synth;
    }

    fn ensure_fallback(&mut self, idx: usize) -> bool {
        if idx >= self.fallback_paths.len() {
            return false;
        }
        if self.fallback_faces[idx].is_some() {
            return true;
        }
        let path = self.fallback_paths[idx].clone();
        let Some(map) = Mapping::open(&path) else { return false };
        let bytes = map.slice();
        let Ok(font) = FontRef::try_from_slice(bytes) else { return false };
        self.fallback_faces[idx] = Some(Face { font, _map: map });
        true
    }

    /// Resolve a character to (font key, glyph id). Keys 0..=3 are primary
    /// style faces; 4+ index the outline fallback fonts. Returns glyph 0 when
    /// nothing in the chain covers the character.
    pub fn resolve(&mut self, style: u8, ch: char) -> (u8, u16) {
        let s = self.ensure_face(style).unwrap_or(0);
        if let Some(face) = self.faces[s as usize].as_ref() {
            let gid = face.font.glyph_id(ch).0;
            if gid != 0 {
                return (s, gid);
            }
        }
        for i in 0..self.fallback_paths.len() {
            if self.ensure_fallback(i) {
                if let Some(face) = self.fallback_faces[i].as_ref() {
                    let gid = face.font.glyph_id(ch).0;
                    if gid != 0 {
                        return ((4 + i) as u8, gid);
                    }
                }
            }
        }
        (s, 0)
    }

    pub fn needs_fallback(&mut self, style: u8, ch: char) -> bool {
        self.resolve(style, ch).0 >= 4
    }

    /// Returns (font bytes, pixels per font unit) for shaping with rustybuzz.
    pub fn shape_data(&mut self, style: u8) -> Option<(&'static [u8], f32)> {
        let s = self.ensure_face(style)? as usize;
        let face = self.faces[s].as_ref()?;
        let height_units = face.font.height_unscaled();
        if height_units <= 0.0 {
            return None;
        }
        Some((face._map.slice(), self.effective_px() / height_units))
    }

    pub fn glyph(&mut self, font_key: u8, gid: u16) -> &RasterGlyph {
        let fk = if font_key < 4 {
            self.ensure_face(font_key).unwrap_or(0)
        } else {
            let i = (font_key - 4) as usize;
            if self.ensure_fallback(i) { font_key } else { 0 }
        };
        let key = (fk, gid);
        if !self.cache.contains_key(&key) {
            let px = self.effective_px();
            let glyph = GlyphId(gid).with_scale_and_position(px, point(0.0, 0.0));
            let face = if fk < 4 {
                self.faces[fk as usize].as_ref()
            } else {
                self.fallback_faces.get((fk - 4) as usize).and_then(|f| f.as_ref())
            };
            let rg = match face.and_then(|f| f.font.outline_glyph(glyph)) {
                Some(outlined) => {
                    let b = outlined.px_bounds();
                    let w = b.width() as usize;
                    let h = b.height() as usize;
                    let left = b.min.x as i32;
                    let top = b.min.y as i32;
                    if w == 0 || h == 0 || w > 512 || h > 512 {
                        RasterGlyph::empty()
                    } else {
                        let mut cov = vec![0u8; w * h];
                        outlined.draw(|x, y, c| {
                            let (x, y) = (x as usize, y as usize);
                            if x < w && y < h {
                                cov[y * w + x] = (c * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                            }
                        });
                        RasterGlyph { w, h, left, top, cov }
                    }
                }
                None => RasterGlyph::empty(),
            };
            if self.cache.len() >= 4096 {
                self.cache.clear();
            }
            self.cache.insert(key, rg);
        }
        &self.cache[&key]
    }

    /// Drop file-backed font pages from this process's RSS; they refault on demand.
    pub fn drop_pages(&self) {
        for face in self.faces.iter().flatten().chain(self.fallback_faces.iter().flatten()) {
            unsafe {
                libc::madvise(face._map.ptr, face._map.len, libc::MADV_DONTNEED);
            }
        }
    }
}

fn font_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Some(h) = std::env::var_os("HOME") {
        let h = std::path::PathBuf::from(h);
        dirs.push(h.join(".local/share/fonts"));
        dirs.push(h.join(".fonts"));
    }
    if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
        if !x.is_empty() {
            dirs.push(std::path::PathBuf::from(x).join("fonts"));
        }
    }
    for d in ["/usr/local/share/fonts", "/usr/share/fonts", "/run/host/fonts"] {
        dirs.push(std::path::PathBuf::from(d));
    }
    dirs
}

fn scan_font_dir(dir: &std::path::Path, depth: usize, out: &mut Vec<String>) {
    if depth == 0 || out.len() >= 6000 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_font_dir(&path, depth - 1, out);
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".ttf") || lower.ends_with(".otf") || lower.ends_with(".ttc") {
                out.push(path.to_string_lossy().into_owned());
            }
        }
    }
}

fn all_font_files() -> Vec<String> {
    let mut out = Vec::new();
    for d in font_dirs() {
        scan_font_dir(&d, 6, &mut out);
    }
    out
}

fn resolve_fallbacks(primary: &[Option<String>; 4]) -> Vec<String> {
    let prim = primary[0].as_deref().unwrap_or("");
    let files = all_font_files();
    let mut candidates: Vec<String> = Vec::new();
    let needles = [
        "notosanssymbols2", "notosanssymbols", "caskaydiacoven", "notosanscjk", "notosansmonocjk",
        "notosanssc", "notosanstc", "notosansjp", "notosanskr", "droidsansfallback",
        "wqy-zenhei", "wqy-microhei", "unifont", "notosans-", "dejavusansmono", "liberationmono",
    ];
    for needle in needles {
        for f in &files {
            let name = f.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
            if !name.contains(needle) || f == prim {
                continue;
            }
            // Skip common non-regular faces to keep the fallback list tight.
            if name.contains("italic") || name.contains("bold") || name.contains("oblique") {
                continue;
            }
            if !candidates.iter().any(|c| c == f) {
                candidates.push(f.clone());
            }
            if candidates.len() >= 12 {
                break;
            }
        }
        if candidates.len() >= 12 {
            break;
        }
    }
    let mut out = Vec::new();
    for c in candidates {
        if c != prim && std::path::Path::new(&c).exists() && !out.iter().any(|p| p == &c) {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_fallback_if_installed() {
        let Some(mut fs) = FontSet::new(15.5, 1.0, None) else { return };
        let has_symbols2 = fs.fallback_paths.iter().any(|p| p.contains("NotoSansSymbols2"));
        if !has_symbols2 {
            return;
        }
        let (fk, gid) = fs.resolve(STYLE_REGULAR, '\u{1F4E6}');
        assert!(fk >= 4, "package emoji should use fallback");
        assert!(gid != 0);
        let g = fs.glyph(fk, gid);
        assert!(g.w > 0 && g.h > 0);
        // Nerd Font PUA icons stay on the primary face.
        let (pk, pg) = fs.resolve(STYLE_REGULAR, '\u{e0a0}');
        assert!(pk < 4 && pg != 0);
    }
}

fn find_in_dir_for_family(files: &[String], family: &str) -> [Option<String>; 4] {
    let styles = ["regular", "bold", "italic", "bolditalic"];
    let mut found: [Option<String>; 4] = [None, None, None, None];
    for f in files {
        let name = f.rsplit('/').next().unwrap_or("").to_ascii_lowercase();
        let stem = name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&name);
        if !stem.starts_with(family) {
            continue;
        }
        let rest = &stem[family.len()..];
        // Normalize separators for matching (handles e.g. `-Regular` and `-NerdFontMono-Regular`).
        let rest_clean: String = rest.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        if rest_clean.ends_with("bolditalic") || rest_clean.ends_with("boldoblique") {
            if found[3].is_none() {
                found[3] = Some(f.clone());
            }
        } else if rest_clean.ends_with("bold") {
            if found[1].is_none() {
                found[1] = Some(f.clone());
            }
        } else if rest_clean.ends_with("italic") || rest_clean.ends_with("oblique") {
            if found[2].is_none() {
                found[2] = Some(f.clone());
            }
        } else if rest_clean.ends_with("regular") || rest_clean.ends_with("mono") {
            if found[0].is_none() {
                found[0] = Some(f.clone());
            }
        }
    }
    let _ = styles;
    found
}

fn resolve_paths(
    custom: Option<&str>,
    bold: Option<&str>,
    italic: Option<&str>,
    bold_italic: Option<&str>,
) -> [Option<String>; 4] {
    let explicit = [bold, italic, bold_italic];
    if let Some(custom) = custom {
        if !custom.is_empty() {
            if std::path::Path::new(custom).exists() {
                let reg = Some(custom.to_string());
                let mut out = [reg, None, None, None];
                for i in 0..3 {
                    if let Some(e) = explicit[i] {
                        if std::path::Path::new(e).exists() {
                            out[i + 1] = Some(e.to_string());
                            continue;
                        }
                        eprintln!("wisp: font: configured style font `{}` not found", e);
                    }
                    let desired = ["Bold", "Italic", "BoldItalic"][i];
                    let candidate = if custom.contains("Regular") {
                        custom.replace("Regular", desired)
                    } else {
                        // Try sibling next to a custom font without "Regular" in the name.
                        let p = std::path::Path::new(custom);
                        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                        let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("ttf");
                        let base = stem.trim_end_matches(['-', '_']);
                        p.with_file_name(format!("{}-{}.{}", base, desired, ext)).to_string_lossy().into_owned()
                    };
                    if candidate != custom && std::path::Path::new(&candidate).exists() {
                        out[i + 1] = Some(candidate);
                    }
                }
                for (i, label) in ["bold", "italic", "bold-italic"].iter().enumerate() {
                    if out[i + 1].is_none() {
                        eprintln!("wisp: font: no {} face found for `{}`; using synthetic style", label, custom);
                    }
                }
                return out;
            }
            eprintln!("wisp: font: configured font `{}` not found; falling back to default search", custom);
        }
    }
    let files = all_font_files();
    let families = [
        "caskaydiacoven", "adwaitamono", "liberationmono", "dejavusansmono", "notosansmono",
    ];
    for family in families {
        let set = find_in_dir_for_family(&files, family);
        if set[0].is_some() {
            return set;
        }
    }
    [None, None, None, None]
}

#[cfg(test)]
impl FontSet {
    /// Deterministic faux font for golden-frame tests (no system font dependency).
    pub fn test_fixture(cell_w: usize, cell_h: usize, baseline: i32) -> FontSet {
        let (w, h) = (7usize, 9usize);
        let mut cov = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                let c = if x == 0 || y == 0 || x + 1 == w || y + 1 == h || x == y {
                    190
                } else if (x * 3 + y) % 5 == 0 {
                    70
                } else {
                    0
                };
                cov[y * w + x] = c;
            }
        }
        let mut cache = HashMap::new();
        cache.insert((0u8, 0u16), RasterGlyph { w, h, left: 0, top: -(h as i32) + 1, cov });
        FontSet {
            px: 16.0,
            dpi: 1.0,
            cell_w,
            cell_h,
            baseline,
            paths: [None, None, None, None],
            faces: [None, None, None, None],
            synth: [(false, false); 4],
            fallback_paths: Vec::new(),
            fallback_faces: Vec::new(),
            cache,
        }
    }
}
