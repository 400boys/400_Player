#!/usr/bin/env python3
"""Builds the animated-GIF fixtures of the real-media tests (needs Pillow).

ffmpeg's GIF encoder only writes images that are kept in place; these files exercise what real
GIFs also do: images smaller than the canvas, transparency, "restore to background" and "restore
to previous" disposal, local palettes, a missing global palette entry, interlacing, odd delays.
"""
import random
import sys
from PIL import Image, ImageDraw

W, H = 64, 48


def frames(n, seed, transparent=False, small=False, palette_per_frame=False):
    rnd = random.Random(seed)
    out = []
    for i in range(n):
        if small:
            w, h = rnd.randint(8, 40), rnd.randint(6, 30)
            x, y = rnd.randint(0, W - w), rnd.randint(0, H - h)
        else:
            w, h, x, y = W, H, 0, 0
        im = Image.new("RGBA", (w, h), (0, 0, 0, 0) if transparent else (20 * i % 256, 40, 90, 255))
        d = ImageDraw.Draw(im)
        for _ in range(6):
            x0, y0 = rnd.randint(0, w - 1), rnd.randint(0, h - 1)
            x1, y1 = rnd.randint(x0, w - 1), rnd.randint(y0, h - 1)
            col = (rnd.randint(0, 255), rnd.randint(0, 255), rnd.randint(0, 255), 255)
            d.rectangle([x0, y0, x1, y1], fill=col)
        out.append((im, (x, y)))
    return out


def save(name, imgs, disposal, durations, interlace=False, local_palettes=False):
    # Compose each image on a full-size RGBA canvas and let Pillow cut the changed rectangle,
    # except when the images are meant to be smaller than the canvas.
    pal = []
    for im, (x, y) in imgs:
        canvas = Image.new("RGBA", (W, H), (0, 0, 0, 0))
        canvas.paste(im, (x, y))
        p = canvas.convert("RGB").quantize(colors=32 if local_palettes else 64, method=Image.Quantize.MEDIANCUT)
        a = canvas.getchannel("A")
        if a.getextrema()[0] == 0:
            mask = a.point(lambda v: 255 if v == 0 else 0)
            p.paste(255, mask=mask)  # index 255 = transparent
        pal.append(p)
    pal[0].save(
        name,
        save_all=True,
        append_images=pal[1:],
        duration=durations,
        loop=0,
        disposal=disposal,
        transparency=255 if any(p.info.get("transparency") is not None or p.histogram()[255] > 0 for p in pal) else None,
        interlace=interlace,
        optimize=False,
    )


def lzw(indices, min_bits=8):
    """GIF LZW without any compression: a clear code every 250 literals keeps the code width at 9 bits."""
    clear, end = 1 << min_bits, (1 << min_bits) + 1
    codes, run = [], 0
    for v in indices:
        if run == 0:
            codes.append(clear)
        codes.append(v)
        run = (run + 1) % 250
    codes.append(end)
    acc = nbits = 0
    out = bytearray()
    for c in codes:
        acc |= c << nbits
        nbits += min_bits + 1
        while nbits >= 8:
            out.append(acc & 255)
            acc >>= 8
            nbits -= 8
    if nbits:
        out.append(acc & 255)
    return bytes(out)


def sub_blocks(data):
    out = bytearray()
    for i in range(0, len(data), 255):
        chunk = data[i : i + 255]
        out.append(len(chunk))
        out += chunk
    out.append(0)
    return bytes(out)


def interlaced_rows(h):
    return list(range(0, h, 8)) + list(range(4, h, 8)) + list(range(2, h, 4)) + list(range(1, h, 2))


def write_gif(name, imgs, global_palette=None):
    """imgs: dicts with indices (h x w list), left, top, interlace, delay, disposal, transparent, palette."""
    out = bytearray(b"GIF89a")
    flags = 0x70 | (0x80 | 7 if global_palette else 0)
    out += bytes([W & 255, W >> 8, H & 255, H >> 8, flags, 0, 0])
    if global_palette:
        out += bytes(global_palette)
    out += b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\x00\x00\x00"
    for im in imgs:
        rows = im["indices"]
        h, w = len(rows), len(rows[0])
        t = im.get("transparent")
        out += bytes([0x21, 0xF9, 4, (im.get("disposal", 1) << 2) | (1 if t is not None else 0), im["delay"] & 255, im["delay"] >> 8, t or 0, 0])
        pal = im.get("palette")
        il = im.get("interlace", False)
        out += bytes([0x2C, im.get("left", 0) & 255, 0, im.get("top", 0) & 255, 0, w & 255, w >> 8, h & 255, h >> 8, (0x80 | 7 if pal else 0) | (0x40 if il else 0)])
        if pal:
            out += bytes(pal)
        order = interlaced_rows(h) if il else range(h)
        flat = [v for r in order for v in rows[r]]
        out += bytes([8]) + sub_blocks(lzw(flat))
    out.append(0x3B)
    open(name, "wb").write(out)


def make_interlaced(out):
    rnd = random.Random(7)
    pal = [(i * 5 % 256, i * 3 % 256, 255 - i) for i in range(256)]
    flat = [c for rgb in pal for c in rgb]
    imgs = []
    for f in range(40):
        rows = [[(x * 3 + y * 5 + f * 17 + rnd.randint(0, 3)) % 256 for x in range(W)] for y in range(H)]
        imgs.append({"indices": rows, "interlace": True, "delay": 4 + f % 10, "disposal": 1})
    write_gif(f"{out}/gif_interlaced.gif", imgs, flat)
    # No global palette at all: every image brings its own, and the third is smaller than the canvas.
    imgs = []
    for f in range(40):
        pal2 = [(f * 40 % 256, (i * 7) % 256, (i * 3 + f * 50) % 256) for i in range(256)]
        w, h = (W, H) if f % 5 != 2 else (40, 30)
        rows = [[(x * 4 + y * 2 + f * 31) % 256 for x in range(w)] for y in range(h)]
        imgs.append({"indices": rows, "interlace": f % 2 == 0, "delay": 10, "disposal": 1, "palette": [c for rgb in pal2 for c in rgb], "left": 8 if f % 5 == 2 else 0, "top": 5 if f % 5 == 2 else 0})
    write_gif(f"{out}/gif_no_gct.gif", imgs, None)


if __name__ == "__main__":
    out = sys.argv[1] if len(sys.argv) > 1 else "."
    # Delays in ms (a GIF counts centiseconds): 0 and 10 ms are the odd ones. About 3.5 s in all, so that the
    # seeks of the test fall inside the clip.
    d = [0, 10, 30, 70, 250, 40, 40, 10, 40, 40, 40, 90] * 6
    save(f"{out}/gif_dispose_bg.gif", frames(len(d), 1, transparent=True, small=True), 2, d)
    save(f"{out}/gif_dispose_prev.gif", frames(len(d), 2, transparent=True, small=True), 3, d)
    save(f"{out}/gif_keep_small.gif", frames(len(d), 3, transparent=True, small=True), 1, d)
    save(f"{out}/gif_local_palettes.gif", frames(40, 4), 1, [100] * 40, local_palettes=True)
    make_interlaced(out)
