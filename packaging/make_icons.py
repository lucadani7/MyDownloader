#!/usr/bin/env python3
"""Turns the icon drawn in gui/icon.rs into the image files the packages need.

    ICON_DUMP=/tmp/icon.rgba ICON_SIZE=1024 \\
        cargo test --features gui --bin mydownloader-gui dump
    python3 packaging/make_icons.py /tmp/icon.rgba

Writes assets/icons/icon-<size>.png, assets/icons/mydownloader.ico and
assets/icons/mydownloader.icns. Needs Pillow. The results are committed, so only
whoever changes the drawing has to run this.
"""
import sys
from pathlib import Path

from PIL import Image

SIZE = 1024
PNG_SIZES = [16, 32, 48, 64, 128, 256, 512]
ICO_SIZES = [(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)]

raw = Path(sys.argv[1]).read_bytes()
if len(raw) != SIZE * SIZE * 4:
    sys.exit(f"expected {SIZE}x{SIZE} RGBA ({SIZE * SIZE * 4} bytes), got {len(raw)}")
master = Image.frombytes("RGBA", (SIZE, SIZE), raw)

out = Path(__file__).resolve().parent.parent / "assets" / "icons"
out.mkdir(parents=True, exist_ok=True)

for n in PNG_SIZES:
    master.resize((n, n), Image.LANCZOS).save(out / f"icon-{n}.png", optimize=True)
master.resize((256, 256), Image.LANCZOS).save(out / "mydownloader.ico", sizes=ICO_SIZES)
master.save(out / "mydownloader.icns")  # Pillow writes the sizes up to 1024 itself
print("wrote", *sorted(p.name for p in out.iterdir()))
