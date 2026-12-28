#!/usr/bin/env python3
"""Render PNG contact sheets of every vesper scheme (dark + light).

Parses the base-16 palettes and UI tuples out of src/render.rs and the
scheme order/names out of src/config.rs, then draws one card per
(scheme, mode) with the same sample lines as `vesper --theme-preview`.
Stdlib only: PNG writing via zlib, text via libfreetype (ctypes) when
available, else a tiny built-in 5x7 bitmap font.

Usage: python3 tools/theme_previews.py [output-dir]   (default: themes/)
"""
import ctypes
import glob
import os
import re
import struct
import sys
import zlib

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def parse_schemes():
    cfg = open(os.path.join(ROOT, "src/config.rs")).read()
    m = re.search(r"pub const ALL[^=]*=\s*\[(.*?)\];", cfg, re.S)
    order = re.findall(r"Scheme::(\w+)", m.group(1))
    names = dict(re.findall(r'Scheme::(\w+) => "([^"]+)"', cfg))
    return [(v, names[v]) for v in order]


def parse_themes():
    src = open(os.path.join(ROOT, "src/render.rs")).read()
    base = {}
    for keys, body in re.findall(
        r"((?:\(Scheme::\w+, (?:true|false)\)\s*\|?\s*)+)=> \[(.*?)\]", src, re.S
    ):
        vals = [int(x, 16) for x in re.findall(r"0x([0-9a-fA-F]+)", body)]
        assert len(vals) == 16, (keys, len(vals))
        for var, dark in re.findall(r"\(Scheme::(\w+), (true|false)\)", keys):
            base[(var, dark == "true")] = vals
    ui = {}
    for var, dark, body in re.findall(r"\((?:Scheme::(\w+)|_), (true|false)\) => \(([^)]*)\)", src):
        vals = [int(x, 16) for x in re.findall(r"0x([0-9a-fA-F]+)", body)]
        assert len(vals) == 10, (var, dark, len(vals))
        ui[(var or "Default", dark == "true")] = vals
    themes = {}
    for key, b in base.items():
        themes[key] = (b, ui[key])
    return themes


# ---------- tiny 5x7 bitmap font (fallback) ----------
F5 = {
    "a": "01110 10001 10001 11111 10001 10001 10001",
    "b": "11110 10001 10001 11110 10001 10001 11110",
    "c": "01110 10001 10000 10000 10000 10001 01110",
    "d": "11110 10001 10001 10001 10001 10001 11110",
    "e": "11111 10000 10000 11110 10000 10000 11111",
    "f": "11111 10000 10000 11110 10000 10000 10000",
    "g": "01110 10001 10000 10111 10001 10001 01111",
    "h": "10001 10001 10001 11111 10001 10001 10001",
    "i": "01110 00100 00100 00100 00100 00100 01110",
    "j": "00111 00010 00010 00010 00010 10010 01100",
    "k": "10001 10010 10100 11000 10100 10010 10001",
    "l": "10000 10000 10000 10000 10000 10000 11111",
    "m": "10001 11011 10101 10101 10001 10001 10001",
    "n": "10001 11001 10101 10011 10001 10001 10001",
    "o": "01110 10001 10001 10001 10001 10001 01110",
    "p": "11110 10001 10001 11110 10000 10000 10000",
    "q": "01110 10001 10001 10001 10101 10010 01101",
    "r": "11110 10001 10001 11110 10100 10010 10001",
    "s": "01111 10000 10000 01110 00001 00001 11110",
    "t": "11111 00100 00100 00100 00100 00100 00100",
    "u": "10001 10001 10001 10001 10001 10001 01110",
    "v": "10001 10001 10001 10001 10001 01010 00100",
    "w": "10001 10001 10001 10101 10101 10101 01010",
    "x": "10001 01010 00100 00100 00100 01010 10001",
    "y": "10001 10001 01010 00100 00100 00100 00100",
    "z": "11111 00001 00010 00100 01000 10000 11111",
    "0": "01110 10001 10011 10101 11001 10001 01110",
    "1": "00100 01100 00100 00100 00100 00100 01110",
    "2": "01110 10001 00001 00110 01000 10000 11111",
    "3": "11110 00001 00001 01110 00001 00001 11110",
    "4": "00010 00110 01010 10010 11111 00010 00010",
    "5": "11111 10000 11110 00001 00001 10001 01110",
    "6": "00110 01000 10000 11110 10001 10001 01110",
    "7": "11111 00001 00010 00100 01000 01000 01000",
    "8": "01110 10001 10001 01110 10001 10001 01110",
    "9": "01110 10001 10001 01111 00001 00010 01100",
    " ": "00000 00000 00000 00000 00000 00000 00000",
    "-": "00000 00000 00000 01110 00000 00000 00000",
    "+": "00000 00100 00100 01110 00100 00100 00000",
    "@": "01110 10001 10101 10101 10110 10000 01110",
    "~": "00000 00000 01001 10110 01001 00000 00000",
    "/": "00001 00010 00010 00100 01000 10000 10000",
    "$": "00100 01111 10100 01110 00101 11110 00100",
    ".": "00000 00000 00000 00000 00000 01100 01100",
    ",": "00000 00000 00000 00000 01100 00100 01000",
    "!": "00100 00100 00100 00100 00100 00000 00100",
    "?": "01110 10001 00001 00110 00100 00000 00100",
    "(": "00010 00100 01000 01000 01000 00100 00010",
    ")": "01000 00100 00010 00010 00010 00100 01000",
    "{": "00010 00100 00100 01100 00100 00100 00010",
    "}": "01000 00100 00100 00110 00100 00100 01000",
    '"': "01010 01010 00000 00000 00000 00000 00000",
    ";": "00000 00000 01100 01100 00000 01100 01000",
    ":": "00000 01100 01100 00000 01100 01100 00000",
    "=": "00000 00000 11111 00000 11111 00000 00000",
    "'": "00100 00100 01000 00000 00000 00000 00000",
    "<": "00010 00100 01000 10000 01000 00100 00010",
    ">": "01000 00100 00010 00001 00010 00100 01000",
    "_": "00000 00000 00000 00000 00000 00000 11111",
    "|": "00100 00100 00100 00100 00100 00100 00100",
    "#": "01010 01010 11111 01010 11111 01010 01010",
    "%": "11001 11010 00010 00100 01000 01011 10011",
    "*": "00000 10101 01110 11111 01110 10101 00000",
    "&": "01100 10010 10100 01000 10101 10010 01101",
    "^": "00100 01010 10001 00000 00000 00000 00000",
    "`": "01000 01000 00100 00000 00000 00000 00000",
    "\\": "10000 10000 01000 00100 00010 00001 00001",
    "[": "01110 01000 01000 01000 01000 01000 01110",
    "]": "01110 00010 00010 00010 00010 00010 01110",
}


def glyph5(ch):
    g = F5.get(ch)
    if g is None:
        g = F5.get(ch.lower()) or F5["?"]
    return [row for row in g.split()]


# ---------- freetype via ctypes ----------
class FTBitmap(ctypes.Structure):
    _fields_ = [("rows", ctypes.c_uint), ("width", ctypes.c_uint),
                ("pitch", ctypes.c_int), ("buffer", ctypes.POINTER(ctypes.c_ubyte)),
                ("num_grays", ctypes.c_ushort), ("pixel_mode", ctypes.c_ubyte),
                ("palette_mode", ctypes.c_ubyte), ("palette", ctypes.c_void_p)]


class FTGlyphSlotRec(ctypes.Structure):
    _fields_ = [("library", ctypes.c_void_p), ("face", ctypes.c_void_p),
                ("next", ctypes.c_void_p), ("glyph_index", ctypes.c_uint),
                ("generic", ctypes.c_void_p * 2), ("metrics", ctypes.c_long * 8),
                ("linearHoriAdvance", ctypes.c_long),
                ("linearVertAdvance", ctypes.c_long),
                ("advance", ctypes.c_long * 2), ("format", ctypes.c_uint),
                ("bitmap", FTBitmap), ("bitmap_left", ctypes.c_int),
                ("bitmap_top", ctypes.c_int)]


class FTFaceRec(ctypes.Structure):
    _fields_ = [("num_faces", ctypes.c_long), ("face_index", ctypes.c_long),
                ("face_flags", ctypes.c_long), ("style_flags", ctypes.c_long),
                ("num_glyphs", ctypes.c_long), ("family_name", ctypes.c_char_p),
                ("style_name", ctypes.c_char_p), ("num_fixed_sizes", ctypes.c_int),
                ("available_sizes", ctypes.c_void_p), ("num_charmaps", ctypes.c_int),
                ("charmaps", ctypes.c_void_p), ("generic", ctypes.c_void_p * 2),
                ("bbox", ctypes.c_long * 4), ("units_per_EM", ctypes.c_ushort),
                ("ascender", ctypes.c_short), ("descender", ctypes.c_short),
                ("height", ctypes.c_short), ("max_advance_width", ctypes.c_short),
                ("max_advance_height", ctypes.c_short),
                ("underline_position", ctypes.c_short),
                ("underline_thickness", ctypes.c_short),
                ("glyph", ctypes.POINTER(FTGlyphSlotRec)),
                ("size", ctypes.c_void_p), ("charmap", ctypes.c_void_p)]


class FreeType:
    def __init__(self, path, px=14):
        self.ft = ctypes.CDLL("libfreetype.so.6")
        self.lib = ctypes.c_void_p()
        assert self.ft.FT_Init_FreeType(ctypes.byref(self.lib)) == 0
        self.face_pp = ctypes.c_void_p()
        rc = self.ft.FT_New_Face(self.lib, path.encode(), 0, ctypes.byref(self.face_pp))
        assert rc == 0, f"FT_New_Face rc={rc}"
        self.face_pp = ctypes.cast(self.face_pp, ctypes.POINTER(FTFaceRec))
        assert self.ft.FT_Set_Pixel_Sizes(self.face_pp, 0, px) == 0
        self.px = px

    @property
    def face(self):
        return self.face_pp.contents

    def glyph(self, ch):
        idx = self.ft.FT_Get_Char_Index(self.face_pp, ord(ch))
        if idx == 0:
            idx = self.ft.FT_Get_Char_Index(self.face_pp, ord("?"))
        assert self.ft.FT_Load_Glyph(self.face_pp, idx, 0) == 0
        assert self.ft.FT_Render_Glyph(self.face.glyph, 0) == 0
        slot = self.face.glyph.contents
        bm = slot.bitmap
        rows = []
        if bm.rows and bm.buffer:
            base = ctypes.cast(bm.buffer, ctypes.c_void_p).value
            for r in range(bm.rows):
                rows.append(ctypes.string_at(base + r * abs(bm.pitch), bm.width))
        return (slot.advance[0] / 64.0, slot.bitmap_left, slot.bitmap_top, rows)


def find_ttf():
    for pat in ("DejaVuSansMono.ttf", "DejaVuSans.ttf", "*.ttf"):
        hits = sorted(glob.glob("/usr/share/fonts/truetype/**/" + pat, recursive=True))
        if hits:
            mono = [h for h in hits if "Mono" in h]
            return (mono or hits)[0]
    return None


# ---------- canvas ----------
def rgb(c):
    return ((c >> 16) & 255, (c >> 8) & 255, c & 255)


class Canvas:
    def __init__(self, w, h, bg):
        self.w, self.h = w, h
        self.px = bytearray(rgb(bg)) * (w * h)

    def set(self, x, y, c):
        if 0 <= x < self.w and 0 <= y < self.h:
            i = (y * self.w + x) * 3
            self.px[i:i + 3] = bytes(rgb(c))

    def blend(self, x, y, c, a):
        if a == 0 or not (0 <= x < self.w and 0 <= y < self.h):
            return
        i = (y * self.w + x) * 3
        fr, fg_, fb = rgb(c)
        k = 255 - a
        self.px[i] = (self.px[i] * k + fr * a) // 255
        self.px[i + 1] = (self.px[i + 1] * k + fg_ * a) // 255
        self.px[i + 2] = (self.px[i + 2] * k + fb * a) // 255

    def rect(self, x, y, w, h, c):
        for yy in range(max(0, y), min(self.h, y + h)):
            row = (yy * self.w) * 3
            for xx in range(max(0, x), min(self.w, x + w)):
                i = row + xx * 3
                self.px[i:i + 3] = bytes(rgb(c))


class Renderer:
    def __init__(self, ft=None, scale=1):
        self.ft = ft
        self.scale = scale  # bitmap-font pixel scale

    def text_width(self, s):
        if self.ft:
            return sum(self.ft.glyph(c)[0] for c in s)
        return len(s) * 6 * self.scale

    def baseline_h(self):
        return self.ft.px if self.ft else 7 * self.scale

    def draw(self, cv, x, y_baseline, s, color):
        if self.ft:
            pen = float(x)
            for ch in s:
                adv, left, top, rows = self.ft.glyph(ch)
                for r, row in enumerate(rows):
                    for ci, a in enumerate(row):
                        cv.blend(int(pen) + left + ci,
                                 y_baseline - top + r, color, a)
                pen += adv
            return pen
        pen = x
        for ch in s:
            rows = glyph5(ch)
            for r, row in enumerate(rows):
                for ci, bit in enumerate(row):
                    if bit == "1":
                        cv.rect(pen + ci * self.scale,
                                y_baseline - 7 * self.scale + r * self.scale,
                                self.scale, self.scale, color)
            pen += 6 * self.scale
        return pen


def write_png(path, cv):
    def chunk(tag, data):
        c = struct.pack(">I", len(data)) + tag + data
        return c + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    raw = bytearray()
    stride = cv.w * 3
    for y in range(cv.h):
        raw.append(0)
        raw += cv.px[y * stride:(y + 1) * stride]
    png = (b"\x89PNG\r\n\x1a\n"
           + chunk(b"IHDR", struct.pack(">IIBBBBB", cv.w, cv.h, 8, 2, 0, 0, 0))
           + chunk(b"IDAT", zlib.compress(bytes(raw), 9))
           + chunk(b"IEND", b""))
    open(path, "wb").write(png)


def sheet(themes, schemes, dark, rnd, out_path):
    lh = rnd.baseline_h() + 8
    card_w, col_gap, row_gap, pad = 470, 12, 12, 10
    cols = 2
    rows = (len(schemes) + cols - 1) // cols
    head_h = lh + 4
    sw_h = 14
    card_h = head_h + 4 * lh + sw_h + 6 + lh + pad
    W = pad + cols * (card_w + col_gap) + pad
    H = pad + rows * (card_h + row_gap) + pad
    cv = Canvas(W, H, 0x303030 if dark else 0xB8B8B8)
    for n, (var, sid) in enumerate(schemes):
        base, ui = themes[(var, dark)]
        (fg, bg, cursor, selection, ui_bg, ui_fg, ui_active_bg,
         ui_active_fg, border, split) = ui
        cx = pad + (n % cols) * (card_w + col_gap)
        cy = pad + (n // cols) * (card_h + row_gap)
        cv.rect(cx, cy, card_w, card_h, bg)
        # header strip
        cv.rect(cx, cy, card_w, head_h, border)
        rnd.draw(cv, cx + pad, cy + head_h - 5,
                 f" {sid} - {'dark' if dark else 'light'} - {n + 1} ", ui_active_fg)
        x = cx + pad
        y = cy + head_h + lh - 4
        # prompt line
        rnd.draw(cv, x, y, "user@vesper ", base[2])
        p = rnd.draw(cv, x + rnd.text_width("user@vesper "), y, "~/wisp ", base[4])
        p = rnd.draw(cv, int(p), y, "$ cargo build ", fg)
        rnd.draw(cv, int(p), y, "--release", base[6])
        y += lh
        p = rnd.draw(cv, x, y, "fn main", base[5])
        p = rnd.draw(cv, int(p), y, "() { ", base[4])
        p = rnd.draw(cv, int(p), y, 'println!("hello, themes"', base[2])
        rnd.draw(cv, int(p), y, "); }", base[4])
        y += lh
        p = rnd.draw(cv, x, y, "  - outdated palette  ", base[1])
        rnd.draw(cv, int(p), y, "+ 30 new themes", base[2])
        y += lh
        # selection sample
        sel = "selected text sample"
        sw_ = int(rnd.text_width(sel)) + 8
        top = y - rnd.baseline_h() - 2
        cv.rect(x, top, sw_, rnd.baseline_h() + 6, selection)
        rnd.draw(cv, x + 4, y, sel, fg)
        y += lh + 2
        # palette swatches
        bw = (card_w - 2 * pad) // 16
        for i, c in enumerate(base):
            cv.rect(x + i * bw, y, bw - 2, sw_h, c)
        y += sw_h + 6
        # footer strip
        cv.rect(cx, cy + card_h - lh - 2, card_w, lh + 2, ui_bg)
        rnd.draw(cv, cx + pad, cy + card_h - 7, "  tab bar - status - accent", ui_fg)
    write_png(out_path, cv)
    print(f"wrote {out_path} ({W}x{H}, {len(schemes)} cards)")


def main():
    out_dir = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "themes")
    os.makedirs(out_dir, exist_ok=True)
    schemes = parse_schemes()
    themes = parse_themes()
    ttf = find_ttf()
    if ttf:
        print(f"font: {ttf} (freetype)")
        rnd = Renderer(FreeType(ttf, 14))
    else:
        print("font: built-in 5x7 bitmap (no TTF found)")
        rnd = Renderer(None, 2)
    sheet(themes, schemes, True, rnd, os.path.join(out_dir, "preview-dark.png"))
    sheet(themes, schemes, False, rnd, os.path.join(out_dir, "preview-light.png"))


if __name__ == "__main__":
    main()
