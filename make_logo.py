"""Render the new app logo (dark circle + golden ring + play triangle)
from the Android vector paths into the PNG/ICO assets the app uses.

The geometry mirrors `new_logo.xml` (the source vector the design team
provided): a #0F172A disc, a #FFD700 ring of width 2.2 on r=10.8, and a
play triangle M8.5,17 V7 l10,5 -10,5 z inside a 24-unit viewport.
Re-run `python make_logo.py` from the repo root after editing it.

The ICO is written by hand: 32-bit DIB frames for 16-128 px and a PNG
frame for 256 px. That is the layout Windows expects; PNG-compressed
frames at small sizes are only half-supported and some GDI paths (the
window caption icon, for one) draw them distorted.
"""
import io
import struct

from PIL import Image, ImageDraw

VIEW = 24.0
SS = 8  # supersample factor
# The vector's disc touches the 24-unit viewport edge (r=12). At 16 px that
# means the ring is clipped by the pixel grid and the icon reads as a dark
# square, so the artwork is drawn at 21/24 of the canvas, leaving ~1 px of
# breathing room around the ring at caption size.
ART = 21.0 / 24.0

def hexc(s, a=255):
    s = s.lstrip('#')
    return (int(s[0:2], 16), int(s[2:4], 16), int(s[4:6], 16), a)

DARK = hexc('#0F172A')
GOLD = hexc('#FFD700')

def render(size):
    """Render at `size` px using an 8x supersampled canvas."""
    big = size * SS
    img = Image.new('RGBA', (big, big), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    k = big / VIEW * ART  # viewport units -> pixels, with the safe margin
    c = big / 2.0         # centre of the 24-unit viewport

    # 1. Solid dark background circle: M12,0 A12,12 ... (center 12,12 r 12)
    d.ellipse([c - 12 * k, c - 12 * k, c + 12 * k, c + 12 * k], fill=DARK)

    # 2. Golden ring: stroke 2.2 centred on r=10.8, re-filled dark inside
    #    (drawing transparent would punch a hole through the background).
    r_out = (10.8 + 2.2 / 2) * k
    r_in = (10.8 - 2.2 / 2) * k
    d.ellipse([c - r_out, c - r_out, c + r_out, c + r_out], fill=GOLD)
    d.ellipse([c - r_in, c - r_in, c + r_in, c + r_in], fill=DARK)

    # 3. Play triangle: M8.5,17 V7 l10,5 -10,5 z
    pts = [(c + (x - 12) * k, c + (y - 12) * k)
           for x, y in ((8.5, 17), (8.5, 7), (18.5, 12))]
    d.polygon(pts, fill=GOLD)

    return img.resize((size, size), Image.LANCZOS)

def dib_frame(img):
    """32-bit BGRA DIB frame (BITMAPINFOHEADER + XOR pixels + AND mask)."""
    w, h = img.size
    px = img.load()
    header = struct.pack('<IiiHHIIiiII',
                         40, w, h * 2, 1, 32, 0, 0, 0, 0, 0, 0)
    rows = []
    for y in range(h - 1, -1, -1):  # bottom-up
        row = bytearray()
        for x in range(w):
            r, g, b, a = px[x, y]
            row += bytes((b, g, r, a))
        rows.append(bytes(row))
    xor = b''.join(rows)

    # AND mask: 1 bpp, rows padded to 4 bytes, all zero (alpha does the work)
    mask_row = b'\x00' * (((w + 31) // 32) * 4)
    and_mask = mask_row * h
    return header + xor + and_mask

def png_frame(img):
    buf = io.BytesIO()
    img.save(buf, format='PNG')
    return buf.getvalue()

def write_ico(path, frames):
    """frames: list of (size, Image). 256 px is stored as PNG, the rest DIB."""
    entries = []
    blobs = []
    offset = 6 + 16 * len(frames)
    for size, img in frames:
        blob = png_frame(img) if size >= 256 else dib_frame(img)
        entries.append(struct.pack('<BBBBHHII',
                                   size if size < 256 else 0,
                                   size if size < 256 else 0,
                                   0, 0, 1, 32, len(blob), offset))
        blobs.append(blob)
        offset += len(blob)
    with open(path, 'wb') as f:
        f.write(struct.pack('<HHH', 0, 1, len(frames)))
        for e in entries:
            f.write(e)
        for b in blobs:
            f.write(b)

sizes = [16, 20, 24, 32, 40, 48, 64, 120, 128, 256]
frames = {s: render(s) for s in sizes}

# PNG assets embedded by the media server / used at runtime
for s, name in [(32, 'icon-32.png'), (48, 'icon-48.png'), (120, 'icon-120.png')]:
    frames[s].save(f'rust_app/assets/{name}', 'PNG')
    print(f'wrote rust_app/assets/{name} ({s}x{s})')

# Multi-size .ico for the EXE resource (build.rs uses ..\icon.ico).
# 20 and 40 px cover the 125 % / 200 % caption sizes so Windows never has to
# resample a neighbouring frame for the title bar.
write_ico('icon.ico', [(s, frames[s]) for s in [16, 20, 24, 32, 40, 48, 64, 128, 256]])
print('wrote icon.ico [16, 20, 24, 32, 40, 48, 64, 128, 256] with DIB frames')

# Preview strip for visual check
prev = Image.new('RGBA', (4 * 96 + 5 * 8, 96 + 16), hexc('#FFFFFF'))
x = 8
for s in (48, 32, 24, 16):
    im = frames[s].resize((80, 80), Image.NEAREST if s <= 24 else Image.LANCZOS)
    prev.paste(im, (x, 8), im)
    x += 96
prev.save(r'C:\Users\Admin\AppData\Local\Temp\stp_logo_preview.png')
print('preview saved')
