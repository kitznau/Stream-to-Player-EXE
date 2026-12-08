"""Render the new app logo (dark circle + golden ring + play triangle)
from the Android vector paths into the PNG/ICO assets the app uses.

The geometry mirrors `new_logo.xml` (the source vector the design team
provided): a #0F172A disc, a #FFD700 ring of width 2.2 on r=10.8, and a
play triangle M8.5,17 V7 l10,5 -10,5 z inside a 24-unit viewport.
Re-run `python make_logo.py` from the repo root after editing it.
"""
from PIL import Image, ImageDraw

VIEW = 24.0
SS = 8  # supersample factor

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
    k = big / VIEW  # viewport units -> pixels

    # 1. Solid dark background circle: M12,0 A12,12 ... (center 12,12 r 12)
    d.ellipse([(12 - 12) * k, (12 - 12) * k, (12 + 12) * k, (12 + 12) * k],
              fill=DARK)

    # 2. Golden ring: stroke 2.2 centred on r=10.8, re-filled dark inside
    #    (drawing transparent would punch a hole through the background).
    r_out = (10.8 + 2.2 / 2) * k
    r_in = (10.8 - 2.2 / 2) * k
    d.ellipse([12 * k - r_out, 12 * k - r_out, 12 * k + r_out, 12 * k + r_out],
              fill=GOLD)
    d.ellipse([12 * k - r_in, 12 * k - r_in, 12 * k + r_in, 12 * k + r_in],
              fill=DARK)

    # 3. Play triangle: M8.5,17 V7 l10,5 -10,5 z
    d.polygon([(8.5 * k, 17 * k), (8.5 * k, 7 * k), (18.5 * k, 12 * k)],
              fill=GOLD)

    return img.resize((size, size), Image.LANCZOS)

sizes = [16, 24, 32, 48, 64, 120, 128, 256]
frames = {s: render(s) for s in sizes}

# PNG assets embedded by the media server / used at runtime
for s, name in [(32, 'icon-32.png'), (48, 'icon-48.png'), (120, 'icon-120.png')]:
    frames[s].save(f'rust_app/assets/{name}', 'PNG')
    print(f'wrote rust_app/assets/{name} ({s}x{s})')

# Multi-size .ico for the EXE resource (build.rs uses ..\icon.ico)
ico_sizes = [16, 24, 32, 48, 64, 128, 256]
frames[256].save('icon.ico', format='ICO',
                 sizes=[(s, s) for s in ico_sizes],
                 append_images=[frames[s] for s in ico_sizes[:-1]])
print('wrote icon.ico', ico_sizes)

# Preview strip for visual check
prev = Image.new('RGBA', (4 * 96 + 5 * 8, 96 + 16), hexc('#FFFFFF'))
x = 8
for s in (48, 32, 24, 16):
    im = frames[s].resize((80, 80), Image.NEAREST if s <= 24 else Image.LANCZOS)
    prev.paste(im, (x, 8), im)
    x += 96
prev.save(r'C:\Users\Admin\AppData\Local\Temp\stp_logo_preview.png')
print('preview saved')
