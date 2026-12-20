"""Собирает assets/PhoneGallery.ico из assets/icon.svg.

Каждый размер (16–256 px) рисуется из SVG отдельно, а не уменьшается из 256,
чтобы маленькие иконки оставались чёткими.

    pip install cairosvg pillow
    python assets/make_icon.py
"""
import io
import os

import cairosvg
from PIL import Image

HERE = os.path.dirname(os.path.abspath(__file__))
SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]


def render(svg: bytes, size: int) -> Image.Image:
    png = cairosvg.svg2png(bytestring=svg, output_width=size, output_height=size)
    return Image.open(io.BytesIO(png)).convert("RGBA")


def main() -> None:
    with open(os.path.join(HERE, "icon.svg"), "rb") as f:
        svg = f.read()
    imgs = [render(svg, s) for s in SIZES]
    big = imgs[-1]
    big.save(
        os.path.join(HERE, "PhoneGallery.ico"),
        format="ICO",
        sizes=[(s, s) for s in SIZES],
        append_images=imgs[:-1],
    )
    big.save(os.path.join(HERE, "icon-256.png"))
    print("PhoneGallery.ico:", ", ".join(f"{s}" for s in SIZES))


if __name__ == "__main__":
    main()
