#!/usr/bin/env python3
"""Draws the tab icons in the logo's monoline style and writes them as raw
64x64 RGBA (white + alpha) to assets/tabs/<name>.rgba; the app tints them
(teal normally, white on the selected tab). Unreal and Python get icons in the
same style (a cube for engine objects, a snake) rather than their trademarked logos.
Run: python3 assets/make_tab_icons.py   (needs Pillow; output is committed)
     add --preview <file.png> to also write a contact sheet,
     and --png docs/icons for the README's teal PNGs."""
from PIL import Image, ImageDraw
import math, os, sys

S = 512
W = 42  # stroke width at 512 px (~5 px at 64)
here = os.path.dirname(os.path.abspath(__file__))
out_dir = os.path.join(here, "tabs")


def canvas():
    im = Image.new("L", (S, S), 0)
    return im, ImageDraw.Draw(im)


def line(d, pts, w=W):
    d.line(pts, fill=255, width=w, joint="curve")
    for x, y in (pts[0], pts[-1]):
        d.ellipse([x - w / 2, y - w / 2, x + w / 2, y + w / 2], fill=255)


def ring(d, cx, cy, r, w=W):
    d.ellipse([cx - r - w / 2, cy - r - w / 2, cx + r + w / 2, cy + r + w / 2], fill=255)
    d.ellipse([cx - r + w / 2, cy - r + w / 2, cx + r - w / 2, cy + r - w / 2], fill=0)


def dot(d, cx, cy, r):
    d.ellipse([cx - r, cy - r, cx + r, cy + r], fill=255)


def arrow_head(d, tip, frm, size=70, w=W):
    ang = math.atan2(tip[1] - frm[1], tip[0] - frm[0])
    for s in (-1, 1):
        a = ang + math.pi + s * 0.55
        line(d, [tip, (tip[0] + size * math.cos(a), tip[1] + size * math.sin(a))], w)


def scanner():
    im, d = canvas()
    ring(d, 215, 215, 135)
    line(d, [(318, 318), (440, 440)], w=58)
    # memory bars inside the lens
    for x, h in ((160, 70), (215, 120), (270, 90)):
        line(d, [(x, 215 + h / 2), (x, 215 - h / 2)], w=34)
    return im


def table():
    im, d = canvas()
    d.rounded_rectangle([64, 84, 448, 428], radius=56, outline=255, width=W)
    # two rows: a ticked (filled) box and an empty one, each with a value line
    for i, y in enumerate((196, 316)):
        box = [112, y - 40, 192, y + 40]
        if i == 0:
            d.rounded_rectangle(box, radius=18, fill=255)
        else:
            d.rounded_rectangle(box, radius=18, outline=255, width=26)
        line(d, [(240, y), (392, y)], w=38)
    return im


def pointers():
    im, d = canvas()
    a, b, c = (104, 380), (256, 150), (408, 360)
    dot(d, *a, 46)
    ring(d, *b, 44, w=36)
    ring(d, *c, 62, w=34)
    dot(d, *c, 22)
    # a -> b and b -> c, stopping short of the nodes
    def short(p, q, cut0, cut1):
        dx, dy = q[0] - p[0], q[1] - p[1]
        n = math.hypot(dx, dy)
        return (p[0] + dx * cut0 / n, p[1] + dy * cut0 / n), (q[0] - dx * cut1 / n, q[1] - dy * cut1 / n)
    for p, q, c0, c1 in ((a, b, 70, 86), (b, c, 78, 104)):
        s, e = short(p, q, c0, c1)
        line(d, [s, e], w=34)
        arrow_head(d, e, s, size=56, w=34)
    return im


def unreal():
    # isometric cube seen from above: engine objects
    im, d = canvas()
    cx, cy, r = 256, 256, 196
    pts = [(cx + r * math.cos(math.radians(a)), cy + r * math.sin(math.radians(a))) for a in range(-90, 270, 60)]
    line(d, pts + [pts[0]])
    for k in (1, 3, 5):  # upper right, bottom, upper left
        line(d, [(cx, cy), pts[k]])
    return im


def python():
    # coiled snake: S-curve body, head with an eye and a forked tongue
    im, d = canvas()
    w = 50
    # upper loop (head end) and lower loop, drawn as thick arcs
    d.arc([136, 70, 376, 270], start=90, end=360, fill=255, width=w)
    d.arc([136, 242, 376, 442], start=270, end=180, fill=255, width=w)
    # tail end
    dot(d, 136 + w / 2, 342, w / 2)
    # head at the end of the upper arc (angle 360 -> right side, y=170)
    hx, hy = 362, 170
    d.ellipse([hx - 52, hy - 46, hx + 60, hy + 46], fill=255)
    d.ellipse([hx + 8, hy - 26, hx + 30, hy - 4], fill=0)  # eye
    line(d, [(hx + 58, hy + 6), (hx + 104, hy + 6)], w=14)
    line(d, [(hx + 104, hy + 6), (hx + 124, hy - 12)], w=12)
    line(d, [(hx + 104, hy + 6), (hx + 124, hy + 24)], w=12)
    return im


def unity():
    # curly braces around a dot: C# classes (IL2CPP), not the Unity logo
    im, d = canvas()
    for sgn in (-1, 1):
        x0 = 256 + sgn * 120   # brace spine
        xt = 256 + sgn * 70    # tips (curl inwards)
        xm = 256 + sgn * 190   # middle point (outwards)
        pts = []
        for t in range(0, 101):
            y = 70 + 372 * t / 100
            # spine bulges toward the middle at y=256, tips curl outwards at the ends
            k = abs(y - 256) / 186
            x = x0 + (xm - x0) * max(0, 1 - k * 6) + (xt - x0) * max(0, (k - 0.82) / 0.18) ** 2
            pts.append((x, y))
        line(d, pts)
    dot(d, 256, 256, 40)
    return im


ICONS = {"scanner": scanner, "table": table, "pointers": pointers, "unreal": unreal, "python": python, "unity": unity}

if __name__ == "__main__":
    os.makedirs(out_dir, exist_ok=True)
    small = {}
    for name, f in ICONS.items():
        a = f().resize((64, 64), Image.LANCZOS)
        rgba = Image.merge("RGBA", (Image.new("L", a.size, 255),) * 3 + (a,))
        small[name] = rgba
        with open(os.path.join(out_dir, name + ".rgba"), "wb") as fh:
            fh.write(rgba.tobytes())
    print("wrote", ", ".join(f"tabs/{n}.rgba" for n in ICONS))
    if "--png" in sys.argv:  # teal PNGs for the README
        d = sys.argv[sys.argv.index("--png") + 1]
        os.makedirs(d, exist_ok=True)
        for n, f in ICONS.items():
            a = f().resize((96, 96), Image.LANCZOS)
            Image.merge("RGBA", (Image.new("L", a.size, 100), Image.new("L", a.size, 210), Image.new("L", a.size, 200), a)).save(os.path.join(d, n + ".png"))
        print("wrote README icons to", d)
    if "--preview" in sys.argv:
        p = sys.argv[sys.argv.index("--preview") + 1]
        sheet = Image.new("RGBA", (len(ICONS) * 150 + 20, 230), (24, 25, 32, 255))
        teal = Image.new("RGBA", (64, 64), (100, 210, 200, 255))
        for i, (n, ic) in enumerate(small.items()):
            big = Image.composite(Image.new("RGBA", (128, 128), (100, 210, 200, 255)), Image.new("RGBA", (128, 128), (0, 0, 0, 0)), ic.resize((128, 128), Image.LANCZOS).split()[3])
            sheet.alpha_composite(big, (20 + i * 150, 10))
            t = ic.resize((20, 20), Image.LANCZOS).split()[3]
            sheet.alpha_composite(Image.composite(Image.new("RGBA", (20, 20), (255, 255, 255, 255)), Image.new("RGBA", (20, 20), (0, 0, 0, 0)), t), (20 + i * 150 + 54, 170))
        sheet.save(p)
