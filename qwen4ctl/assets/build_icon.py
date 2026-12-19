"""Generate the rounded-square app icon from the Qwen avatar source.

Outputs:
  src/icon64.rgba              64x64 raw RGBA (window / sidebar logo)
  assets/qwen4ctl.ico          multi-size Windows icon (16..256)
  assets/icon-square.png       512px preview
"""
import os
import shutil
from PIL import Image, ImageDraw, ImageFilter, ImageEnhance

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
SRC = os.path.join(HERE, "qwen-avatar.jpg")
OUT_RGBA = os.path.join(HERE, "..", "src", "icon64.rgba")
OUT_ICO = os.path.join(HERE, "qwen4ctl.ico")
DEPLOY_ICOS = [
    os.path.join(ROOT, "qwen4ctl.ico"),
    os.path.join(HERE, "..", "qwen4ctl.ico"),
]

SIZE = 1024
SS = 2
N = SIZE * SS

src = Image.open(SRC).convert("RGB")
# Square crop centered on the face / hat / bow.
cx, cy, radius = 720.0, 650.0, 575.0
crop = src.resize((N, N), Image.LANCZOS, box=(cx - radius, cy - radius, cx + radius, cy + radius))
crop = ImageEnhance.Contrast(crop).enhance(1.04)
crop = ImageEnhance.Color(crop).enhance(1.05)
crop = crop.filter(ImageFilter.UnsharpMask(radius=2.0, percent=55, threshold=2))

# Rounded-square mask (super-sampled, then downscaled for smooth corners).
pad = int(N * 0.03)
rad = int(N * 0.23)
mask = Image.new("L", (N, N), 0)
ImageDraw.Draw(mask).rounded_rectangle((pad, pad, N - pad - 1, N - pad - 1), radius=rad, fill=255)
mask = mask.filter(ImageFilter.GaussianBlur(0.8))

img = Image.new("RGBA", (N, N), (0, 0, 0, 0))
img.paste(crop, (0, 0), mask)

# Subtle rim: light highlight + inner dark hairline keeps it crisp on dark/light taskbars.
rim = Image.new("RGBA", (N, N), (0, 0, 0, 0))
dr = ImageDraw.Draw(rim)
w_out = max(4, int(N * 0.010))
dr.rounded_rectangle((pad + w_out // 2, pad + w_out // 2, N - pad - w_out // 2, N - pad - w_out // 2),
                     radius=max(1, rad - w_out // 2), outline=(255, 255, 255, 170), width=w_out)
img = Image.alpha_composite(img, rim)
rim2 = Image.new("RGBA", (N, N), (0, 0, 0, 0))
dr2 = ImageDraw.Draw(rim2)
w_in = max(3, int(N * 0.006))
dr2.rounded_rectangle((pad + w_out + w_in // 2, pad + w_out + w_in // 2,
                       N - pad - w_out - w_in // 2, N - pad - w_out - w_in // 2),
                      radius=max(1, rad - w_out - w_in // 2), outline=(30, 36, 82, 70), width=w_in)
img = Image.alpha_composite(img, rim2)
img.putalpha(Image.composite(img.getchannel("A"), Image.new("L", (N, N), 0), mask))

master = img.resize((SIZE, SIZE), Image.LANCZOS)
master.save(os.path.join(HERE, "icon-square.png"))
master.resize((512, 512), Image.LANCZOS).save(os.path.join(HERE, "icon-preview.png"))

icon64 = img.resize((64, 64), Image.LANCZOS)
raw = icon64.tobytes()
assert len(raw) == 64 * 64 * 4
with open(OUT_RGBA, "wb") as f:
    f.write(raw)

sizes = [(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)]
master.save(OUT_ICO, format="ICO", sizes=sizes)
for dst in DEPLOY_ICOS:
    shutil.copyfile(OUT_ICO, dst)
print("wrote", os.path.abspath(OUT_ICO), len(raw), "rgba bytes; sizes", sizes)
