//! Font loading (mmap, lazy faces) and glyph rasterization via ab_glyph.

use ab_glyph::{Font, FontRef, GlyphId, PxScale, ScaleFont, point};
use ab_glyph::GlyphImageFormat;
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::ptr;
use std::sync::OnceLock;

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
    /// Premultiplied ARGB pixels for color bitmap glyphs (emoji).
    pub color: Option<Vec<u32>>,
}

impl RasterGlyph {
    pub fn empty() -> RasterGlyph {
        RasterGlyph { w: 0, h: 0, left: 0, top: 0, cov: Vec::new(), color: None }
    }
}

pub struct FontSet {
    pub px: f32,     // logical ab_glyph pixel height
    pub dpi: f32,    // output scale factor
    pub cell_w: usize,
    pub cell_h: usize,
    /// Extra cell-height scale from `line_height` config (1.0 = font metrics).
    pub line_height: f32,
    pub baseline: i32,
    paths: [Option<String>; 4],
    faces: [Option<Face>; 4],
    synth: [(bool, bool); 4],
    fallback_paths: Vec<String>,
    fallback_faces: Vec<Option<Face>>,
    cache: HashMap<(u8, u16), RasterGlyph>,
    cache_bytes: usize,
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
        paths[0].as_ref()?;
        let fallback_paths = resolve_fallbacks(&paths);
        let fallback_faces: Vec<Option<Face>> = (0..fallback_paths.len()).map(|_| None).collect();
        let mut fs = FontSet {
            px,
            dpi,
            cell_w: 1,
            cell_h: 1,
            line_height: 1.0,
            baseline: 1,
            paths,
            faces: [None, None, None, None],
            synth: [(false, false); 4],
            fallback_paths,
            fallback_faces,
            cache: HashMap::new(),
            cache_bytes: 0,
        };
        if fs.ensure_face(STYLE_REGULAR).is_none() {
            {
                let custom = font.filter(|s| !s.is_empty())?;
                eprintln!("vesper: font: cannot load configured font `{}`; falling back to default search", custom);
                fs.paths = resolve_paths(None, None, None, None);
                fs.paths[0].as_ref()?;
                fs.faces = [None, None, None, None];
                fs.synth = [(false, false); 4];
                fs.cache.clear();
                fs.cache_bytes = 0;
                fs.fallback_paths = resolve_fallbacks(&fs.paths);
                fs.fallback_faces = (0..fs.fallback_paths.len()).map(|_| None).collect();
                fs.ensure_face(STYLE_REGULAR)?;
            }
        }
        fs.compute_metrics();
        Some(fs)
    }

    /// Whether the requested style is being synthesized (bold, italic).
    pub fn synthetic(&self, style: u8) -> (bool, bool) {
        self.synth.get(style as usize).copied().unwrap_or((false, false))
    }

    pub fn primary_path(&self) -> Option<&str> {
        self.paths[0].as_deref()
    }

    pub fn clear_glyph_cache(&mut self) {
        self.cache.clear();
        self.cache_bytes = 0;
    }

    pub fn set_size(&mut self, px: f32, dpi: f32) {
        self.px = px.clamp(MIN_FONT_PX, MAX_FONT_PX);
        self.dpi = dpi;
        self.cache.clear();
        self.cache_bytes = 0;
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
        let lh = if self.line_height > 0.0 { self.line_height } else { 1.0 };
        self.cell_h = (total * lh).ceil().max(1.0) as usize;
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
        // Resolve fallbacks: bold/italic missing -> regular (no duplicate probes).
        let mut candidates = [usize::MAX; 4];
        let mut n = 0usize;
        candidates[n] = style;
        n += 1;
        if style == STYLE_BOLD_ITALIC as usize {
            candidates[n] = STYLE_BOLD as usize;
            n += 1;
            candidates[n] = STYLE_ITALIC as usize;
            n += 1;
        }
        if style != STYLE_REGULAR as usize {
            candidates[n] = STYLE_REGULAR as usize;
        }
        for &s in &candidates {
            if s >= 4 {
                continue;
            }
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

    /// Returns (font bytes, pixels per font unit) for shaping a face key with rustybuzz.
    pub fn shape_data_for(&mut self, fk: u8) -> Option<(&'static [u8], f32)> {
        let px = self.effective_px();
        let face = if fk < 4 {
            let s = self.ensure_face(fk)? as usize;
            self.faces[s].as_ref()?
        } else {
            let i = (fk - 4) as usize;
            if !self.ensure_fallback(i) {
                return None;
            }
            self.fallback_faces.get(i)?.as_ref()?
        };
        let height_units = face.font.height_unscaled();
        if height_units <= 0.0 {
            return None;
        }
        Some((face._map.slice(), px / height_units))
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
            let raster = face.and_then(|f| {
                let sz = self.effective_px().max(1.0) as u16;
                f.font.glyph_raster_image2(ab_glyph::GlyphId(gid), sz)
            });
            let color_rg = raster.and_then(|img| {
                if !matches!(img.format, GlyphImageFormat::Png) {
                    return None;
                }
                let (iw, ih, rgba) = decode_png_rgba(img.data)?;
                let target_h = self.cell_h.max(1) as i32;
                let target_w = ((iw as f32 * target_h as f32 / ih.max(1) as f32).round() as i32).max(1);
                if target_w > 512 || target_h > 512 {
                    return None;
                }
                let mut px = vec![0u32; (target_w * target_h) as usize];
                for y in 0..target_h {
                    let fy = ((y as f32 + 0.5) * ih as f32 / target_h as f32 - 0.5).max(0.0);
                    let y0 = (fy.floor() as usize).min(ih - 1);
                    let y1 = (y0 + 1).min(ih - 1);
                    let wy = fy - fy.floor();
                    for x in 0..target_w {
                        let fx = ((x as f32 + 0.5) * iw as f32 / target_w as f32 - 0.5).max(0.0);
                        let x0 = (fx.floor() as usize).min(iw - 1);
                        let x1 = (x0 + 1).min(iw - 1);
                        let wx = fx - fx.floor();
                        let sample = |sx: usize, sy: usize| -> [f32; 4] {
                            let i = (sy * iw + sx) * 4;
                            [rgba[i] as f32, rgba[i + 1] as f32, rgba[i + 2] as f32, rgba[i + 3] as f32]
                        };
                        let p00 = sample(x0, y0);
                        let p10 = sample(x1, y0);
                        let p01 = sample(x0, y1);
                        let p11 = sample(x1, y1);
                        let mut c = [0f32; 4];
                        for k in 0..4 {
                            let top = p00[k] + (p10[k] - p00[k]) * wx;
                            let bot = p01[k] + (p11[k] - p01[k]) * wx;
                            c[k] = (top + (bot - top) * wy).round().clamp(0.0, 255.0);
                        }
                        let (r, g, b, a) = (c[0] as u32, c[1] as u32, c[2] as u32, c[3] as u32);
                        let pr = (r * a + 127) / 255;
                        let pg = (g * a + 127) / 255;
                        let pb = (b * a + 127) / 255;
                        px[(y as usize) * target_w as usize + x as usize] = (a << 24) | (pr << 16) | (pg << 8) | pb;
                    }
                }
                Some(RasterGlyph { w: target_w as usize, h: target_h as usize, left: 0, top: -(self.baseline), cov: Vec::new(), color: Some(px) })
            });
            let rg = if let Some(rg) = color_rg {
                rg
            } else {
            match face.and_then(|f| f.font.outline_glyph(glyph)) {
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
                        RasterGlyph { w, h, left, top, cov, color: None }
                    }
                }
                None => RasterGlyph::empty(),
            }
            };
            let bytes = rg.cov.len() + rg.color.as_ref().map(|c| c.len()).unwrap_or(0);
            if self.cache.len() >= 4096 || self.cache_bytes.saturating_add(bytes) > 8 * 1024 * 1024 {
                self.cache.clear();
                self.cache_bytes = 0;
            }
            self.cache_bytes = self.cache_bytes.saturating_add(bytes);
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

#[derive(Clone)]
pub struct FontChoice {
    pub name: String,
    pub path: String,
}

pub fn font_label(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or(file);
    let base = stem.split('-').next().unwrap_or(stem);
    let chars: Vec<char> = base.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if i > 0 && c.is_uppercase() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).map(|n| n.is_lowercase()).unwrap_or(false);
            if prev.is_lowercase() || prev.is_ascii_digit() || next_lower {
                out.push(' ');
            }
        }
        out.push(c);
    }
    out
}

fn has_mono_hint(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    [
        "mono", "code", "fixed", "console", "courier", "hack", "iosevka", "terminus",
        "inconsolata", "pragmata", "menlo", "consolas", "cascadia", "caskaydia", "anonymous",
        "andale", "typewriter",
    ]
    .iter()
    .any(|k| name.contains(k))
}

fn is_monospace(path: &str) -> bool {
    if !has_mono_hint(path) {
        return false;
    }
    let Some(map) = Mapping::open(path) else { return false };
    let bytes = map.slice();
    let Ok(font) = FontRef::try_from_slice(bytes) else { return false };
    let scaled = font.as_scaled(PxScale::from(32.0));
    let mut min = f32::MAX;
    let mut max = 0.0f32;
    let mut n = 0;
    for ch in ['i', 'M', 'W', 'm', '0', '@', '.', '1'] {
        let gid = scaled.glyph_id(ch);
        if gid.0 == 0 {
            continue;
        }
        let a = scaled.h_advance(gid);
        if a > 0.0 {
            min = min.min(a);
            max = max.max(a);
            n += 1;
        }
    }
    n >= 4 && max > 0.0 && max - min <= 0.5
}

fn is_regular_face(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let styles = [
        "bold", "italic", "oblique", "light", "thin", "medium", "semibold", "extrabold",
        "black", "heavy", "condensed", "expanded",
    ];
    !styles.iter().any(|s| file.contains(s))
}

pub fn mono_fonts() -> &'static [FontChoice] {
    static CACHE: OnceLock<Vec<FontChoice>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut map: HashMap<String, (bool, FontChoice)> = HashMap::new();
        for path in all_font_files() {
            if !is_monospace(&path) {
                continue;
            }
            let name = font_label(&path);
            if name.is_empty() {
                continue;
            }
            let regular = is_regular_face(&path);
            let key = name.to_ascii_lowercase();
            let replace = match map.get(&key) {
                Some((was_regular, _)) => regular && !*was_regular,
                None => true,
            };
            if replace {
                map.insert(key, (regular, FontChoice { name, path }));
            }
        }
        let mut out: Vec<FontChoice> = map.into_values().map(|(_, c)| c).collect();
        out.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.path.cmp(&b.path))
        });
        out
    })
}

fn decode_png_rgba(data: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    use png::{ColorType, Transformations};
    let mut dec = png::Decoder::new(std::io::Cursor::new(data));
    dec.set_transformations(Transformations::normalize_to_color8());
    let mut reader = dec.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let bytes = &buf[..info.buffer_size()];
    let (w, h) = (info.width as usize, info.height as usize);
    let mut out = vec![0u8; w * h * 4];
    match info.color_type {
        ColorType::Rgba => out.copy_from_slice(bytes),
        ColorType::Rgb => {
            for i in 0..w * h {
                out[i * 4] = bytes[i * 3];
                out[i * 4 + 1] = bytes[i * 3 + 1];
                out[i * 4 + 2] = bytes[i * 3 + 2];
                out[i * 4 + 3] = 255;
            }
        }
        ColorType::GrayscaleAlpha => {
            for i in 0..w * h {
                let g = bytes[i * 2];
                out[i * 4] = g;
                out[i * 4 + 1] = g;
                out[i * 4 + 2] = g;
                out[i * 4 + 3] = bytes[i * 2 + 1];
            }
        }
        ColorType::Grayscale => {
            for i in 0..w * h {
                let g = bytes[i];
                out[i * 4] = g;
                out[i * 4 + 1] = g;
                out[i * 4 + 2] = g;
                out[i * 4 + 3] = 255;
            }
        }
        _ => return None,
    }
    Some((w, h, out))
}

fn resolve_fallbacks(primary: &[Option<String>; 4]) -> Vec<String> {
    let prim = primary[0].as_deref().unwrap_or("");
    let files = all_font_files();
    let mut candidates: Vec<String> = Vec::new();
    let needles = [
        "notocoloremoji", "notosanssymbols2", "notosanssymbols", "caskaydiacoven", "notosanscjk", "notosansmonocjk",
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

fn find_in_dir_for_family(files: &[String], family: &str) -> [Option<String>; 4] {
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
        } else if (rest_clean.is_empty() || rest_clean.ends_with("regular")) && found[0].is_none() {
            found[0] = Some(f.clone());
        }
    }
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
                        eprintln!("vesper: font: configured style font `{}` not found", e);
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
                        eprintln!("vesper: font: no {} face found for `{}`; using synthetic style", label, custom);
                    }
                }
                return out;
            }
            eprintln!("vesper: font: configured font `{}` not found; falling back to default search", custom);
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
        cache.insert((0u8, 0u16), RasterGlyph { w, h, left: 0, top: -(h as i32) + 1, cov, color: None });
        FontSet {
            px: 16.0,
            dpi: 1.0,
            cell_w,
            cell_h,
            line_height: 1.0,
            baseline,
            paths: [None, None, None, None],
            faces: [None, None, None, None],
            synth: [(false, false); 4],
            fallback_paths: Vec::new(),
            fallback_faces: Vec::new(),
            cache,
            cache_bytes: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_label_strips_style_and_spaces_camel() {
        assert_eq!(font_label("/x/DejaVuSansMono-Oblique.ttf"), "Deja Vu Sans Mono");
        assert_eq!(font_label("/x/JetBrainsMono-Regular.ttf"), "Jet Brains Mono");
        assert_eq!(font_label("/x/Hack-Regular.ttf"), "Hack");
    }

    #[test]
    fn base_family_file_without_style_suffix_is_regular() {
        let files = vec![
            "/x/DejaVuSansMono.ttf".to_string(),
            "/x/DejaVuSansMono-Bold.ttf".to_string(),
            "/x/DejaVuSansMono-Oblique.ttf".to_string(),
        ];
        let set = find_in_dir_for_family(&files, "dejavusansmono");
        assert_eq!(set[0].as_deref(), Some("/x/DejaVuSansMono.ttf"));
        assert_eq!(set[1].as_deref(), Some("/x/DejaVuSansMono-Bold.ttf"));
        assert_eq!(set[2].as_deref(), Some("/x/DejaVuSansMono-Oblique.ttf"));
    }

    #[test]
    fn file_names_ignore_style_suffix_for_regular_match() {
        let files = vec!["/x/DejaVuSansMono-Regular.ttf".to_string()];
        let set = find_in_dir_for_family(&files, "dejavusansmono");
        assert_eq!(set[0].as_deref(), Some("/x/DejaVuSansMono-Regular.ttf"));
    }

    #[test]
    fn mono_font_listing_is_sorted_and_existing() {
        let choices = mono_fonts();
        for pair in choices.windows(2) {
            assert!(pair[0].name.to_ascii_lowercase() <= pair[1].name.to_ascii_lowercase());
        }
        for c in choices {
            assert!(!c.name.is_empty());
            assert!(std::path::Path::new(&c.path).exists());
        }
    }

    #[test]
    fn color_emoji_if_installed() {
        let Some(mut fs) = FontSet::new(15.5, 1.0, None) else { return };
        if !fs.fallback_paths.iter().any(|p| p.to_ascii_lowercase().contains("coloremoji")) {
            return;
        }
        let (fk, gid) = fs.resolve(STYLE_REGULAR, '\u{1F600}');
        if gid == 0 {
            return;
        }
        let has_color = fs.glyph(fk, gid).color.is_some();
        assert!(has_color, "color emoji glyph should decode to bitmap");
    }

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
