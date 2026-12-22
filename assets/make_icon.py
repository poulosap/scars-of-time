"""Make icon.ico (16-256 px) for Windows from icon.png, the 1024 px master of the icon.

icon.png is the owner's own cracked-clock artwork (a broken gold dial with roman numerals and a
clock hand); icon.svg is the same picture traced to vector. Run:  python make_icon.py  (needs Pillow).
"""
from pathlib import Path

from PIL import Image

HERE = Path(__file__).resolve().parent
SIZES = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256]

master = Image.open(HERE / "icon.png").convert("RGBA")
frames = [master.resize((s, s), Image.LANCZOS) for s in SIZES]
frames[-1].save(HERE / "icon.ico", sizes=[(s, s) for s in SIZES], append_images=frames[:-1])
print("wrote", HERE / "icon.ico", SIZES)
