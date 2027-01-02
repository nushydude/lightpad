"""Deterministic generator for Lightpad's 15 per-file-type Windows .ico assets.

Generates multi-resolution .ico files in assets/icons/ (resource IDs 101..=115)
matching Lightpad's Warm Paper + Sage Green aesthetic, plus an optional visual
contact sheet for verification.
"""

from __future__ import annotations

import argparse
import io
import os
import struct
from pathlib import Path
from typing import Sequence

import numpy as np
from PIL import Image, ImageDraw, ImageFont

REPO_ROOT = Path(__file__).resolve().parent.parent
ICONS_DIR = REPO_ROOT / "assets" / "icons"

# (resource_id, filename, badge_text, badge_hex)
FILE_ICONS: list[tuple[int, str, str, str]] = [
    (101, "file_txt.ico", "TXT", "#556B5D"),
    (102, "file_md.ico", "MD", "#3B6285"),
    (103, "file_json.ico", "JSON", "#B0721F"),
    (104, "file_jsonc.ico", "JSONC", "#8F6532"),
    (105, "file_xml.ico", "XML", "#21746B"),
    (106, "file_html.ico", "HTML", "#BF5236"),
    (107, "file_css.ico", "CSS", "#3264A4"),
    (108, "file_js.ico", "JS", "#AD7E14"),
    (109, "file_ts.ico", "TS", "#29699E"),
    (110, "file_rs.ico", "RS", "#A6482B"),
    (111, "file_py.ico", "PY", "#35698A"),
    (112, "file_toml.ico", "TOML", "#75506B"),
    (113, "file_yaml.ico", "YAML", "#994259"),
    (114, "file_sh.ico", "SH", "#38694A"),
    (115, "file_sql.ico", "SQL", "#604F91"),
]

BMP_SIZES = ()
PNG_SIZES = (16, 20, 24, 32, 48, 64, 256)
ALL_SIZES = PNG_SIZES


def hex_rgba(h: str, alpha: int = 255) -> tuple[int, int, int, int]:
    h = h.lstrip("#")
    return (int(h[0:2], 16), int(h[2:4], 16), int(h[4:6], 16), alpha)


def load_bold_font(size_px: int) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    for candidate in (
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\arialbd.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
    ):
        if os.path.exists(candidate):
            return ImageFont.truetype(candidate, size_px)
    return ImageFont.load_default()


def fit_badge_font(
    draw: ImageDraw.ImageDraw, label: str, max_w: float, max_h: float
) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    for size in range(int(max_h * 0.92), 6, -1):
        font = load_bold_font(size)
        bbox = draw.textbbox((0, 0), label, font=font)
        tw = bbox[2] - bbox[0]
        th = bbox[3] - bbox[1]
        if tw <= max_w and th <= max_h:
            return font
    return load_bold_font(8)


def render_large_icon(size: int, badge_text: str, badge_hex: str) -> Image.Image:
    """Render 32, 48, 64, 256 px icons with 4x supersampling."""
    scale = 4
    w = size * scale
    h = size * scale

    img = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)

    # Page geometry (matches Explorer document icon proportions)
    pad_x = w * 0.145
    pad_top = h * 0.065
    pad_bot = h * 0.065
    left = pad_x
    right = w - pad_x
    top = pad_top
    bottom = h - pad_bot
    fold = (right - left) * 0.27
    radius = (right - left) * 0.11

    # Subtle drop shadow beneath page
    shadow = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    sdraw = ImageDraw.Draw(shadow)
    s_off_y = max(2, int(w * 0.016))
    s_poly = [
        (left + radius, top + s_off_y),
        (right - fold, top + s_off_y),
        (right, top + fold + s_off_y),
        (right, bottom - radius + s_off_y),
        (right - radius, bottom + s_off_y),
        (left + radius, bottom + s_off_y),
        (left, bottom - radius + s_off_y),
        (left, top + radius + s_off_y),
    ]
    sdraw.polygon(s_poly, fill=(32, 36, 33, 36))
    img = Image.alpha_composite(img, shadow)
    draw = ImageDraw.Draw(img)

    # Build a crisp rounded page mask with folded top-right corner
    mask = Image.new("L", (w, h), 0)
    mdraw = ImageDraw.Draw(mask)
    mdraw.rounded_rectangle([left, top, right, bottom], radius=radius, fill=255)
    # Cut off top-right triangle for dog-ear fold
    mdraw.polygon(
        [(right - fold, top - 2), (right + 2, top - 2), (right + 2, top + fold)],
        fill=0,
    )

    # Vertical warm-paper gradient (#FAF9F5 -> #EFECE3)
    y_idx = np.linspace(0.0, 1.0, h, dtype=np.float32)[:, None]
    r_ch = (250 * (1.0 - y_idx) + 239 * y_idx).astype(np.uint8)
    g_ch = (249 * (1.0 - y_idx) + 236 * y_idx).astype(np.uint8)
    b_ch = (245 * (1.0 - y_idx) + 227 * y_idx).astype(np.uint8)
    grad_arr = np.zeros((h, w, 4), dtype=np.uint8)
    grad_arr[:, :, 0] = r_ch
    grad_arr[:, :, 1] = g_ch
    grad_arr[:, :, 2] = b_ch
    grad_arr[:, :, 3] = np.array(mask)
    page = Image.fromarray(grad_arr, "RGBA")
    img = Image.alpha_composite(img, page)
    draw = ImageDraw.Draw(img)

    # Soft warm page border
    border_w = max(scale, int(round(w * 0.016)))
    border_col = (192, 190, 178, 255)
    # Draw border around rounded rectangle then mask out fold corner, then draw fold edge
    border_layer = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    bdraw = ImageDraw.Draw(border_layer)
    bdraw.rounded_rectangle(
        [left, top, right, bottom],
        radius=radius,
        outline=border_col,
        width=border_w,
    )
    # Clear top-right fold triangle on border_layer
    bdraw.polygon(
        [(right - fold, top - 4), (right + 4, top - 4), (right + 4, top + fold)],
        fill=(0, 0, 0, 0),
    )
    img = Image.alpha_composite(img, border_layer)
    draw = ImageDraw.Draw(img)

    # Dog-ear fold shadow & flap
    fold_shadow_off = border_w * 1.4
    draw.polygon(
        [
            (right - fold, top),
            (right - fold + fold_shadow_off * 0.5, top + fold + fold_shadow_off),
            (right, top + fold + fold_shadow_off),
            (right, top + fold),
        ],
        fill=(182, 180, 168, 90),
    )
    flap_r = fold * 0.22
    draw.polygon(
        [
            (right - fold, top),
            (right - fold, top + fold - flap_r * 0.4),
            (right - fold + flap_r * 0.4, top + fold),
            (right, top + fold),
        ],
        fill=(230, 227, 217, 255),
        outline=border_col,
        width=max(1, border_w // 2),
    )
    # Crisp diagonal crease line
    draw.line(
        [(right - fold, top), (right, top + fold)],
        fill=border_col,
        width=border_w,
    )

    # Lightpad signature lines (matching assets/lightpad.ico motif)
    page_w = right - left
    page_h = bottom - top
    line_left = left + page_w * 0.14
    line_color = (122, 134, 123, 215)
    accent_dot_color = (74, 107, 84, 240)
    line_h = max(scale * 2, page_h * 0.056)
    line_r = line_h * 0.5

    y1 = top + page_h * 0.23
    y2 = top + page_h * 0.35
    y3 = top + page_h * 0.47

    draw.rounded_rectangle(
        [line_left, y1, left + page_w * 0.72, y1 + line_h],
        radius=line_r,
        fill=line_color,
    )
    draw.rounded_rectangle(
        [line_left, y2, left + page_w * 0.62, y2 + line_h],
        radius=line_r,
        fill=line_color,
    )
    draw.rounded_rectangle(
        [line_left, y3, left + page_w * 0.48, y3 + line_h],
        radius=line_r,
        fill=line_color,
    )
    # Sage-green accent dot next to line 3
    dot_cx = left + page_w * 0.61
    dot_cy = y3 + line_h * 0.5
    dot_rad = line_h * 0.58
    draw.ellipse(
        [dot_cx - dot_rad, dot_cy - dot_rad, dot_cx + dot_rad, dot_cy + dot_rad],
        fill=accent_dot_color,
    )

    # Colored lower badge pill
    badge_rgba = hex_rgba(badge_hex, 255)
    pill_margin_x = page_w * 0.085
    pill_left = left + pill_margin_x
    pill_right = right - pill_margin_x
    pill_top = top + page_h * 0.605
    pill_bottom = bottom - page_h * 0.095
    pill_r = (pill_bottom - pill_top) * 0.26

    # Subtle pill shadow / highlight
    draw.rounded_rectangle(
        [pill_left, pill_top, pill_right, pill_bottom],
        radius=pill_r,
        fill=badge_rgba,
    )

    # Centered bold text inside badge
    pill_w = pill_right - pill_left
    pill_h = pill_bottom - pill_top
    font = fit_badge_font(draw, badge_text, pill_w * 0.84, pill_h * 0.66)
    cx = (pill_left + pill_right) * 0.5
    cy = (pill_top + pill_bottom) * 0.5
    # Measure exact visual bbox to optically center vertically
    bbox = draw.textbbox((0, 0), badge_text, font=font)
    tw = bbox[2] - bbox[0]
    th = bbox[3] - bbox[1]
    tx = cx - tw * 0.5 - bbox[0]
    ty = cy - th * 0.5 - bbox[1]
    draw.text((tx, ty), badge_text, font=font, fill=(250, 249, 245, 255))

    return img.resize((size, size), Image.Resampling.LANCZOS)


def render_small_icon(size: int, badge_hex: str) -> Image.Image:
    """Pixel-aligned crisp icon for 16x16, 20x20, 24x24 Explorer list/details views."""
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)

    # Exact pixel bounds
    pad_x = max(2, round(size * 0.14))
    top = 1
    bottom = size - 2
    left = pad_x
    right = size - 1 - pad_x
    fold = max(3, round((right - left) * 0.28))

    # Page body fill (#FAF9F5) and border (#A7A597)
    page_pts = [
        (left, top),
        (right - fold, top),
        (right, top + fold),
        (right, bottom),
        (left, bottom),
    ]
    draw.polygon(page_pts, fill=(250, 249, 245, 255))

    # Crisp 1px outline
    outline_col = (165, 163, 150, 255)
    draw.line([(left, top), (right - fold, top)], fill=outline_col, width=1)
    draw.line([(right - fold, top), (right, top + fold)], fill=outline_col, width=1)
    draw.line([(right, top + fold), (right, bottom)], fill=outline_col, width=1)
    draw.line([(right, bottom), (left, bottom)], fill=outline_col, width=1)
    draw.line([(left, bottom), (left, top)], fill=outline_col, width=1)

    # Fold inner crease
    draw.polygon(
        [(right - fold, top), (right - fold, top + fold), (right, top + fold)],
        fill=(226, 223, 212, 255),
    )
    draw.line(
        [(right - fold, top), (right - fold, top + fold), (right, top + fold)],
        fill=outline_col,
        width=1,
    )

    # Two crisp text lines at top-left
    inner_l = left + 2
    inner_r = max(inner_l + 2, right - fold - 1)
    line_col = (132, 144, 134, 255)
    y_l1 = top + max(3, round(size * 0.22))
    y_l2 = y_l1 + (2 if size <= 16 else 3)
    draw.rectangle([inner_l, y_l1, inner_r, y_l1 + (0 if size <= 20 else 1)], fill=line_col)
    draw.rectangle(
        [inner_l, y_l2, max(inner_l + 1, inner_r - 2), y_l2 + (0 if size <= 20 else 1)],
        fill=line_col,
    )

    # Bold high-contrast color band at bottom (instant language recognition at 16px)
    band_top = bottom - max(4, round((bottom - top) * 0.36))
    band_left = left + 1
    band_right = right - 1
    band_bot = bottom - 1
    badge_rgba = hex_rgba(badge_hex, 255)
    draw.rectangle([band_left, band_top, band_right, band_bot], fill=badge_rgba)

    # Subtle 1px light inner stripe inside band to suggest label glyph at tiny size
    if band_bot - band_top >= 4:
        mid_y = (band_top + band_bot) // 2
        stripe_l = band_left + 2
        stripe_r = max(stripe_l + 1, band_right - 2)
        draw.line([(stripe_l, mid_y), (stripe_r, mid_y)], fill=(250, 249, 245, 220), width=1)

    return img


def encode_dib_bmp_frame(img: Image.Image) -> bytes:
    """Encode RGBA PIL Image as 32-bit BGRA ICO DIB (BITMAPINFOHEADER + bottom-up XOR + 1bpp AND)."""
    w, h = img.size
    rgba = np.array(img.convert("RGBA"), dtype=np.uint8)
    # ICO DIB stores rows bottom-up in BGRA order
    flipped = np.flipud(rgba)
    bgra = flipped[:, :, [2, 1, 0, 3]].tobytes()

    # 1bpp AND mask (rows bottom-up, padded to 4-byte boundary per row)
    alpha = flipped[:, :, 3]
    row_stride = ((w + 31) // 32) * 4
    and_mask = bytearray(row_stride * h)
    for y in range(h):
        for x in range(w):
            if alpha[y, x] == 0:
                and_mask[y * row_stride + (x // 8)] |= 0x80 >> (x % 8)

    # BITMAPINFOHEADER: biHeight is doubled (XOR + AND)
    header = struct.pack(
        "<IIIHHIIIIII",
        40,  # biSize
        w,  # biWidth
        h * 2,  # biHeight
        1,  # biPlanes
        32,  # biBitCount
        0,  # biCompression = BI_RGB
        len(bgra) + len(and_mask),  # biSizeImage
        0,
        0,
        0,
        0,
    )
    return header + bgra + bytes(and_mask)


def encode_png_frame(img: Image.Image) -> bytes:
    buf = io.BytesIO()
    img.save(buf, format="PNG", optimize=True, compress_level=9)
    return buf.getvalue()


def write_ico(path: Path, frames: Sequence[tuple[int, bytes]]) -> None:
    count = len(frames)
    header = struct.pack("<HHH", 0, 1, count)
    offset = 6 + count * 16
    entries = bytearray()
    payload = bytearray()
    for size, data in frames:
        dim = 0 if size >= 256 else size
        entries.extend(
            struct.pack(
                "<BBBBHHII",
                dim,
                dim,
                0,
                0,
                1,
                32,
                len(data),
                offset,
            )
        )
        payload.extend(data)
        offset += len(data)
    path.write_bytes(header + bytes(entries) + bytes(payload))


def build_contact_sheet(rendered: dict[int, dict[int, Image.Image]], preview_path: Path) -> None:
    cols = 5
    rows = 3
    cell_w = 240
    cell_h = 190
    sheet_w = cols * cell_w
    sheet_h = rows * cell_h * 2 + 24

    sheet = Image.new("RGBA", (sheet_w, sheet_h), (243, 243, 243, 255))
    draw = ImageDraw.Draw(sheet)
    label_font = load_bold_font(13)

    # Bottom half dark Explorer background
    dark_top = rows * cell_h + 24
    draw.rectangle([0, dark_top, sheet_w, sheet_h], fill=(32, 32, 32, 255))

    for bg_idx, (y_base, txt_col) in enumerate([(0, (40, 40, 40, 255)), (dark_top, (230, 230, 230, 255))]):
        for idx, (res_id, fname, badge, _hex) in enumerate(FILE_ICONS):
            r = idx // cols
            c = idx % cols
            x0 = c * cell_w + 14
            y0 = y_base + r * cell_h + 12

            frames = rendered[res_id]
            # Place 96px preview (from 256), 48px, 32px, 16px side-by-side
            p96 = frames[256].resize((96, 96), Image.Resampling.LANCZOS)
            sheet.alpha_composite(p96, (x0, y0))
            sheet.alpha_composite(frames[48], (x0 + 106, y0 + 2))
            sheet.alpha_composite(frames[32], (x0 + 162, y0 + 18))
            sheet.alpha_composite(frames[16], (x0 + 162, y0 + 62))
            draw.text((x0, y0 + 106), f"#{res_id} {badge} ({fname})", font=label_font, fill=txt_col)

    preview_path.parent.mkdir(parents=True, exist_ok=True)
    sheet.save(preview_path, format="PNG")


def main() -> None:
    parser = argparse.ArgumentParser(description="Generate Lightpad Windows file-type .ico assets.")
    parser.add_argument(
        "--preview",
        type=Path,
        default=None,
        help="Optional output path for a PNG visual contact sheet.",
    )
    args = parser.parse_args()

    ICONS_DIR.mkdir(parents=True, exist_ok=True)
    rendered: dict[int, dict[int, Image.Image]] = {}

    for res_id, filename, badge_text, badge_hex in FILE_ICONS:
        frames_img: dict[int, Image.Image] = {}
        encoded: list[tuple[int, bytes]] = []
        for size in ALL_SIZES:
            if size in (16, 20, 24):
                img = render_small_icon(size, badge_hex)
            else:
                img = render_large_icon(size, badge_text, badge_hex)
            frames_img[size] = img
            if size in BMP_SIZES:
                encoded.append((size, encode_dib_bmp_frame(img)))
            else:
                encoded.append((size, encode_png_frame(img)))

        out_path = ICONS_DIR / filename
        write_ico(out_path, encoded)
        rendered[res_id] = frames_img
        print(f"Generated {out_path.relative_to(REPO_ROOT)} ({out_path.stat().st_size} bytes)")

    if args.preview is not None:
        build_contact_sheet(rendered, args.preview)
        print(f"Preview contact sheet: {args.preview}")


if __name__ == "__main__":
    main()
