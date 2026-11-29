# /// script
# requires-python = ">=3.11"
# dependencies = ["pillow>=13.0"]
# ///
"""Render the README and social-preview banner: R's call sign, the cue that plays when an agent named R
finishes, over the repo slug.

    uv run tools/banner.py

Writes docs/banner@4x.png and docs/banner.png, the 1280x640 one to upload as the social preview.
"""

from __future__ import annotations

import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

REPO = Path(__file__).resolve().parents[1]
SLUG = ("moltinginstar/", "herdr-morse")
WIDTH, HEIGHT = 1280, 640
PAPER, INK, MUTED = (255, 255, 255), (0, 0, 0), (138, 138, 138)
FONT = (Path.home() / "Library/Fonts/IosevkaSS14.ttc", "Iosevka Term SS14", "Bold Extended")
FONT_SIZE = 40
# Between the slug's ink and the bottom edge, in banner pixels.
BOTTOM = 40
# R is dot, dash, dot: a dot is as wide as the code is tall, a dash a little over three dots, with a
# gap of most of a dot between them. Units of 1/1920 of the banner's width.
DOT, DASH, GAP = 222, 720, 179
CODE = (DOT, GAP, DASH, GAP, DOT)


def font(size: int) -> ImageFont.FreeTypeFont:
  path, family, style = FONT
  for index in range(256):
    try:
      face = ImageFont.truetype(str(path), size, index=index)
    except OSError:
      break
    if face.getname() == (family, style):
      return face
  sys.exit(f"banner: {family} {style} is not in {path}")


def compose(scale: int) -> Image.Image:
  size = (WIDTH * scale, HEIGHT * scale)
  banner = Image.new("RGB", size, PAPER)
  draw = ImageDraw.Draw(banner)

  # The code in the middle of the banner.
  unit = size[0] / 1920
  height = DOT * unit
  x = (size[0] - sum(CODE) * unit) / 2
  for index, width in enumerate(CODE):
    if index % 2 == 0:
      box = (x, (size[1] - height) / 2, x + width * unit, (size[1] + height) / 2)
      draw.rounded_rectangle(box, radius=height / 2, fill=INK)
    x += width * unit

  # The slug near the bottom edge.
  face = font(FONT_SIZE * scale)
  left, _, right, bottom = face.getbbox("".join(SLUG))
  x = (size[0] - (right - left)) / 2 - left
  y = size[1] - BOTTOM * scale - bottom
  draw.text((x, y), SLUG[0], font=face, fill=MUTED)
  draw.text((x + face.getlength(SLUG[0]), y), SLUG[1], font=face, fill=INK)
  return banner


def main() -> None:
  out = REPO / "docs"
  master = compose(4)
  master.save(out / "banner@4x.png", optimize=True)
  master.resize((WIDTH, HEIGHT), Image.Resampling.LANCZOS).save(out / "banner.png", optimize=True)
  print(out / "banner.png")


if __name__ == "__main__":
  main()
