"""Regenerate the Windows icon after editing WsmLogo.svg. Requires Pillow and resvg-py."""

from io import BytesIO
from pathlib import Path

from PIL import Image
from resvg_py import svg_to_bytes


source = Path(__file__).resolve().parents[1] / "launcher/Assets/WsmLogo.svg"
sizes = (16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 128, 256)
with Image.open(BytesIO(svg_to_bytes(svg_path=str(source)))) as logo:
    logo.save(source.with_suffix(".ico"), sizes=[(size, size) for size in sizes])
