# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 JuicyMangoCode
# Additional terms under section 7 of the GPL apply. See the NOTICE file.

"""Draws Feather's icon and builds every icon file from it. Needs Pillow.

The icon is a gold feather leaning to the top right, two-toned along its shaft, with three
splits in the vane and the quill showing below it. Running this writes:

- assets/icon/feather-512.png: the master drawing.
- assets/feather.ico: the app icon, every size Windows uses (16 to 256).
- assets/feather-recording.ico: the tray icon while recording, the feather with a red
  dot, at tray sizes (16 to 64, for 100% to 400% display scaling).
- crates/feather-ui/ui/feather.png: the window's icon.

A hand-tuned assets/icon/feather-<size>.png, if one is added, is used for that size
instead of scaling the master. The outputs are committed, so this only needs running
again when the drawing changes: python3 assets/icon.py
"""

import math
from pathlib import Path

from PIL import Image, ImageDraw

HERE = Path(__file__).resolve().parent
SOURCES = HERE / "icon"

S = 4096  # drawn large, scaled down for smooth edges

def bez(p0, p1, p2, p3, n=200):
    out = []
    for i in range(n + 1):
        t = i / n
        a = (1 - t) ** 3; b = 3 * (1 - t) ** 2 * t; c = 3 * (1 - t) * t * t; d = t ** 3
        out.append((a*p0[0]+b*p1[0]+c*p2[0]+d*p3[0], a*p0[1]+b*p1[1]+c*p2[1]+d*p3[1]))
    return out

ANGLE = math.radians(38)  # tip leans to the top right
def place(pts):
    # local units: shaft on the y axis, y up, roughly -260..260; to image pixels
    out = []
    ca, sa = math.cos(ANGLE), math.sin(ANGLE)
    for x, y in pts:
        rx, ry = x * ca + y * sa, -x * sa + y * ca
        out.append((S/2 + rx * S/560, S/2 - ry * S/560 + S*0.0))
    return out

def draw(light=(250, 200, 90), dark=(226, 146, 40), shaft=(92, 52, 18)):
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    pen = ImageDraw.Draw(img)
    tip = (6, 262)
    base_l, base_r = (0, -150), (0, -140)
    # left half of the vane: from the base up its outer edge to the tip, back down the shaft
    left = bez(base_l, (-55, -140), (-175, 110), tip) + [(0, 255), (0, -150)]
    right = bez(base_r, (65, -120), (165, 150), tip) + [(0, 255), (0, -140)]
    pen.polygon(place(left), fill=light + (255,))
    pen.polygon(place(right), fill=dark + (255,))
    # the splits that make it read as a feather: wedges cut into each edge
    clear = (0, 0, 0, 0)
    for cut in ([(-180, 95), (-2, 135), (-180, 128)], [(-170, -5), (-2, 45), (-170, 22)],
                [(180, 60), (2, 25), (180, 95)]):
        pen.polygon(place(cut), fill=clear)
    # the shaft, running past the vane at the bottom as the quill
    quill = bez((0, -250), (0, -150), (2, 60), (6, 250), 120)
    w = S * 0.026
    pts = place(quill)
    for i in range(len(pts) - 1):
        frac = i / len(pts)
        width = w * (1.25 - 0.85 * frac)
        pen.line([pts[i], pts[i + 1]], fill=shaft + (255,), width=max(1, round(width)))
    r = w * 0.6
    x, y = pts[0]
    pen.ellipse((x - r, y - r, x + r, y + r), fill=shaft + (255,))
    return img

def draw_master() -> None:
    """Draws the feather and saves it as the 512-pixel master."""
    big = draw()
    bbox = big.getbbox()
    # centre the drawing in the square with a small margin
    side = max(bbox[2] - bbox[0], bbox[3] - bbox[1])
    margin = side * 0.04
    cx, cy = (bbox[0] + bbox[2]) / 2, (bbox[1] + bbox[3]) / 2
    half = side / 2 + margin
    crop = big.crop((round(cx - half), round(cy - half), round(cx + half), round(cy + half)))
    master = crop.resize((512, 512), Image.LANCZOS)
    master.save(SOURCES / "feather-512.png")


APP_SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]
TRAY_SIZES = [16, 20, 24, 32, 40, 48, 64]
DOT = (232, 53, 53, 255)
DOT_EDGE = (255, 255, 255, 255)
SCALE = 8  # the dot is drawn large, then scaled down for smooth edges


def feather(side: int) -> Image.Image:
    """The hand-made drawing at `side` if there is one, else the master scaled down."""
    own = SOURCES / f"feather-{side}.png"
    if own.exists():
        image = Image.open(own).convert("RGBA")
        if image.size == (side, side):
            return image
    master = Image.open(SOURCES / "feather-512.png").convert("RGBA")
    return master.resize((side, side), Image.LANCZOS)


def with_dot(image: Image.Image) -> Image.Image:
    """`image` with a red recording dot in the bottom-right corner, which the feather
    leaves mostly empty."""
    side = image.size[0]
    big = side * SCALE
    layer = Image.new("RGBA", (big, big), (0, 0, 0, 0))
    pen = ImageDraw.Draw(layer)
    diameter = round(big * 0.48)
    edge = max(SCALE, round(big / 16))
    pen.ellipse(
        (big - diameter, big - diameter, big - 1, big - 1),
        fill=DOT,
        outline=DOT_EDGE,
        width=edge,
    )
    result = image.copy()
    result.alpha_composite(layer.resize((side, side), Image.LANCZOS))
    return result


def save_ico(path: Path, images: list[Image.Image]) -> None:
    largest = max(images, key=lambda i: i.size[0])
    largest.save(
        path,
        sizes=[i.size for i in images],
        append_images=[i for i in images if i is not largest],
    )


def main() -> None:
    draw_master()
    save_ico(HERE / "feather.ico", [feather(s) for s in APP_SIZES])
    save_ico(HERE / "feather-recording.ico", [with_dot(feather(s)) for s in TRAY_SIZES])
    feather(256).save(HERE.parent / "crates" / "feather-ui" / "ui" / "feather.png")


if __name__ == "__main__":
    main()
