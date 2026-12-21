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
    fallback_paths: Vec<String>,
    fallback_faces: Vec<Option<Face>>,
    cache: HashMap<(u8, u16), RasterGlyph>,
}

impl FontSet {
    pub fn new(px: f32, dpi: f32, font: Option<&str>) -> Option<FontSet> {
        let paths = resolve_paths(font);
        if paths[0].is_none() {
            return None;
        }
        let fallback_paths = resolve_fallbacks(&paths);
        let fallback_faces = (0..fallback_paths.len()).map(|_| None).collect();
        let mut fs = FontSet {
            px,
            dpi,
            cell_w: 1,
            cell_h: 1,
            baseline: 1,
            paths,
            faces: [None, None, None, None],
            fallback_paths,
            fallback_faces,
            cache: HashMap::new(),
        };
        fs.ensure_face(STYLE_REGULAR)?;
        fs.compute_metrics();
        Some(fs)
    }

    pub fn set_size(&mut self, px: f32, dpi: f32) {
        self.px = px.clamp(6.0, 96.0);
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
                return Some(s as u8);
            }
            let Some(path) = self.paths[s].as_deref() else { continue };
            let Some(map) = Mapping::open(path) else { continue };
            let bytes = map.slice();
            let Ok(font) = FontRef::try_from_slice(bytes) else { continue };
            self.faces[s] = Some(Face { font, _map: map });
            return Some(s as u8);
        }
        None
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

fn resolve_fallbacks(primary: &[Option<String>; 4]) -> Vec<String> {
    let prim = primary[0].as_deref().unwrap_or("");
    let mut candidates: Vec<String> = [
        "/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf",
        "/usr/share/fonts/noto/NotoSansSymbols-Regular.ttf",
        "/usr/share/fonts/TTF/NotoSansSymbols2-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
        "/usr/share/fonts/TTF/CaskaydiaCoveNerdFontMono-Regular.ttf",
    ].iter().map(|s| s.to_string()).collect();
    // Common CJK / broad-coverage fallback locations (outline fonts only;
    // bitmap-only color emoji are skipped because ab_glyph can't rasterize them).
    let dirs = [
        "/usr/share/fonts/noto-cjk",
        "/usr/share/fonts/opentype/noto",
        "/usr/share/fonts/noto",
        "/usr/share/fonts/truetype/noto",
        "/usr/share/fonts/TTF",
        "/usr/share/fonts/truetype",
    ];
    let needles = [
        "NotoSansCJK", "NotoSansMonoCJK", "NotoSansSC", "NotoSansTC", "NotoSansJP",
        "NotoSansKR", "DroidSansFallback", "wqy-zenhei", "wqy-microhei", "unifont",
        "NotoSans-", "DejaVuSansMono", "LiberationMono",
    ];
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if !(name.ends_with(".ttf") || name.ends_with(".otf") || name.ends_with(".ttc")) {
                continue;
            }
            if !needles.iter().any(|n| name.starts_with(n)) {
                continue;
            }
            let s = path.to_string_lossy().to_string();
            if s != prim && !candidates.iter().any(|c| c == &s) {
                candidates.push(s);
            }
            if candidates.len() >= 12 {
                break;
            }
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

fn resolve_paths(custom: Option<&str>) -> [Option<String>; 4] {
    if let Some(custom) = custom {
        if !custom.is_empty() {
            let p = |suffix: &str| {
                let path = if custom.contains("Regular") {
                    custom.replace("Regular", suffix)
                } else {
                    custom.to_string()
                };
                if std::path::Path::new(&path).exists() { Some(path) } else { None }
            };
            let reg = Some(custom.to_string()).filter(|p| std::path::Path::new(p).exists());
            if reg.is_some() {
                return [reg, p("Bold"), p("Italic"), p("BoldItalic")];
            }
        }
    }
    let dirs = ["/usr/share/fonts/TTF", "/usr/share/fonts", "/usr/share/fonts/truetype"];
    let families: &[(&str, [&str; 4])] = &[
        (
            "CaskaydiaCoveNerdFontMono-",
            ["Regular", "Bold", "Italic", "BoldItalic"],
        ),
        ("AdwaitaMono-", ["Regular", "Bold", "Italic", "BoldItalic"]),
        ("LiberationMono-", ["Regular", "Bold", "Italic", "BoldItalic"]),
    ];
    for dir in dirs {
        for (prefix, suffixes) in families.iter() {
            let make = |i: usize| {
                let path = format!("{}/{}{}.ttf", dir, prefix, suffixes[i]);
                if std::path::Path::new(&path).exists() { Some(path) } else { None }
            };
            let set = [make(0), make(1), make(2), make(3)];
            if set[0].is_some() {
                return set;
            }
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
            fallback_paths: Vec::new(),
            fallback_faces: Vec::new(),
            cache,
        }
    }
}
