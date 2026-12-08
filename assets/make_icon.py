#!/usr/bin/env python3
"""Draws memtamer's icon and writes every format the build needs:
  memtamer.ico      (16..256 px, embedded in the Windows exe via memtamer.rc)
  memtamer.png      (256 px, Linux desktop icon / README)
  icon-64.rgba      (raw 64x64 RGBA, used as the window icon at runtime)
The mark: a monoline "m" in the app's indigo -> teal gradient on a dark tile,
its three legs ending in chip pins (memory, tamed).
Run: python3 assets/make_icon.py   (needs Pillow; output is committed)"""
from PIL import Image, ImageDraw, ImageFilter
import os

S = 1024  # draw big, scale down for smooth edges
here = os.path.dirname(os.path.abspath(__file__))
INDIGO, TEAL = (76, 60, 200), (24, 178, 170)


def lerp(a, b, t):
    return tuple(int(a[i] + (b[i] - a[i]) * t) for i in range(3))


def gradient(c1, c2, diag=True):
    g = Image.new("RGB", (S, S))
    px = g.load()
    for y in range(S):
        for x in range(S):
            t = (x + y) / (2 * S) if diag else y / S
            px[x, y] = lerp(c1, c2, t)
    return g


def m_mask(stroke, pin_w, pin_len, gap):
    """The 'm': three stems joined by two arches, each stem ending in a pin."""
    mk = Image.new("L", (S, S), 0)
    d = ImageDraw.Draw(mk)
    xs = [300, 512, 724]           # stem centres
    top, bottom = 420, 640         # arch centre line / stem end
    r = (xs[1] - xs[0]) / 2        # arch radius
    h = stroke / 2
    for x in xs:
        d.rectangle([x - h, top, x + h, bottom], fill=255)
        # pin: narrower foot below a gap, like a chip leg
        d.rounded_rectangle([x - pin_w / 2, bottom + gap, x + pin_w / 2, bottom + gap + pin_len], radius=pin_w / 2, fill=255)
    for a, b in ((xs[0], xs[1]), (xs[1], xs[2])):
        cx = (a + b) / 2
        d.pieslice([cx - r - h, top - r - h, cx + r + h, top + r + h], 180, 360, fill=255)
        d.pieslice([cx - r + h, top - r + h, cx + r - h, top + r - h], 180, 360, fill=0)
    # rounded bottom ends of the stems
    for x in xs:
        d.ellipse([x - h, bottom - h, x + h, bottom + h], fill=255)
    return mk


# Dark tile with a soft gradient edge.
tile = Image.new("L", (S, S), 0)
m = 40
ImageDraw.Draw(tile).rounded_rectangle([m, m, S - m, S - m], radius=230, fill=255)
img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
img.paste(gradient((34, 35, 50), (18, 19, 27), diag=False), (0, 0), tile)
edge = Image.new("L", (S, S), 0)
ImageDraw.Draw(edge).rounded_rectangle([m, m, S - m, S - m], radius=230, outline=255, width=14)
img.paste(gradient(INDIGO, TEAL), (0, 0), edge.point(lambda v: v * 70 // 255))

# Glow, then the mark itself.
mark = m_mask(stroke=104, pin_w=58, pin_len=96, gap=38)
glow = mark.filter(ImageFilter.GaussianBlur(40)).point(lambda v: v * 150 // 255)
img.paste(gradient(INDIGO, TEAL), (0, 0), Image.composite(glow, Image.new("L", (S, S), 0), tile))
img.paste(gradient((120, 104, 255), (40, 220, 205)), (0, 0), mark)

# Orientation dot, like pin 1 on a chip.
ImageDraw.Draw(img).ellipse([214, 196, 278, 260], fill=TEAL + (255,))

sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
img.resize((256, 256), Image.LANCZOS).save(os.path.join(here, "memtamer.png"))
img.save(os.path.join(here, "memtamer.ico"), sizes=[(s, s) for s in sizes])
with open(os.path.join(here, "icon-64.rgba"), "wb") as f:
    f.write(img.resize((64, 64), Image.LANCZOS).tobytes())
print("wrote memtamer.ico, memtamer.png, icon-64.rgba")
