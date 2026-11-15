#!/usr/bin/env python3
"""Draws memtamer's icon and writes every format the build needs:
  memtamer.ico      (16..256 px, embedded in the Windows exe via memtamer.rc)
  memtamer.png      (256 px, Linux desktop icon / README)
  icon-64.rgba      (raw 64x64 RGBA, used as the window icon at runtime)
Run: python3 assets/make_icon.py   (needs Pillow; output is committed)"""
from PIL import Image, ImageDraw, ImageFont
import os

S = 1024  # draw big, scale down for smooth edges
here = os.path.dirname(os.path.abspath(__file__))

def lerp(a, b, t):
    return tuple(int(a[i] + (b[i] - a[i]) * t) for i in range(3))

# Background: diagonal indigo -> teal gradient in a rounded square.
grad = Image.new("RGB", (S, S))
px = grad.load()
c1, c2 = (76, 60, 200), (24, 178, 170)
for y in range(S):
    for x in range(S):
        px[x, y] = lerp(c1, c2, (x + y) / (2 * S))
mask = Image.new("L", (S, S), 0)
m = 40
ImageDraw.Draw(mask).rounded_rectangle([m, m, S - m, S - m], radius=220, fill=255)
img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
img.paste(grad, (0, 0), mask)
d = ImageDraw.Draw(img)

# White memory chip with pins.
cx0, cy0, cx1, cy1 = 250, 250, S - 250, S - 250
pin_w, pin_l = 46, 90
for i in range(4):
    p = cy0 + 70 + i * ((cy1 - cy0 - 140 - pin_w) / 3)
    d.rounded_rectangle([cx0 - pin_l, p, cx0 + 10, p + pin_w], radius=16, fill="white")
    d.rounded_rectangle([cx1 - 10, p, cx1 + pin_l, p + pin_w], radius=16, fill="white")
    q = cx0 + 70 + i * ((cx1 - cx0 - 140 - pin_w) / 3)
    d.rounded_rectangle([q, cy0 - pin_l, q + pin_w, cy0 + 10], radius=16, fill="white")
    d.rounded_rectangle([q, cy1 - 10, q + pin_w, cy1 + pin_l], radius=16, fill="white")
d.rounded_rectangle([cx0, cy0, cx1, cy1], radius=70, fill="white")

# Bold "m" in the gradient's dark end.
font = ImageFont.truetype("/usr/share/fonts/google-noto/NotoSans-Bold.ttf", 470)
box = d.textbbox((0, 0), "m", font=font)
tw, th = box[2] - box[0], box[3] - box[1]
d.text(((S - tw) / 2 - box[0], (S - th) / 2 - box[1] - 6), "m", font=font, fill=(60, 52, 170))

sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
img.resize((256, 256), Image.LANCZOS).save(os.path.join(here, "memtamer.png"))
img.save(os.path.join(here, "memtamer.ico"), sizes=[(s, s) for s in sizes])
with open(os.path.join(here, "icon-64.rgba"), "wb") as f:
    f.write(img.resize((64, 64), Image.LANCZOS).tobytes())
print("wrote memtamer.ico, memtamer.png, icon-64.rgba")
