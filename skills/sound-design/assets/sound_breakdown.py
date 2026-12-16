#!/usr/bin/env python3
"""Reusable Real-Time Object-Locked Sound Breakdown Renderer.

Renders an annotated sound-design breakdown video combining:
  1. Object-locked visual overlays directly on the picture:
     - Single clean scene-harmonized ring locked to each sounding object
     - Crisp center hollow anchor dot (○) + straight white leader line
     - Translucent frosted scene-tinted rounded monospace label card
       with bold lead-in title + real-time typewriter reveal synced to audio entry
  2. Extended obsidian sound-analysis deck directly underneath the picture
     (zero obstruction of the footage):
     - Active real .wav file roster with pitch/processing tags & live RMS meters
     - Live stacked white wireframe spectrum ridges
     - Minimal full-duration composition ARC timeline + playhead needle

Requirements: Python 3.10+, NumPy, Pillow, FFmpeg (all local, zero network).
Can be imported as a module (`render_breakdown(...)`) or invoked via CLI:
    python3 sound_breakdown.py --spec breakdown.json [--preview]
"""
from __future__ import annotations

import argparse
import json
import math
import subprocess as sp
from pathlib import Path
from typing import Any

import numpy as np
from PIL import Image, ImageDraw, ImageFilter, ImageFont

SR = 48000
ASSETS_FONTS_DIR = Path(__file__).resolve().parent / "fonts"
FONT_REG_PATH = "/System/Library/Fonts/SFNS.ttf"
FONT_MONO_TTC = "/System/Library/Fonts/Menlo.ttc"
FONT_MONO_FALLBACK = "/System/Library/Fonts/SFNSMono.ttf"


def _load_font(path: str | Path, size: int, index: int = 0, wght: int | None = None) -> ImageFont.FreeTypeFont:
    try:
        f = ImageFont.truetype(str(path), size, index=index)
        if wght is not None:
            try:
                f.set_variation_by_axes([wght])
            except Exception:
                pass
        return f
    except Exception:
        try:
            return ImageFont.truetype(FONT_MONO_FALLBACK, size)
        except Exception:
            return ImageFont.load_default()


def build_fonts(scale: float = 2.0, font_family: str = "geist-mono") -> dict[str, ImageFont.FreeTypeFont]:
    """Load bundled OFL monospace font pair (Regular + SemiBold/Medium) for both
    floating object cards and the extended obsidian sound deck."""
    S = scale
    fam = font_family.lower().strip()
    if fam == "geist-mono" and (ASSETS_FONTS_DIR / "GeistMono-VF.ttf").exists():
        p = ASSETS_FONTS_DIR / "GeistMono-VF.ttf"
        reg = lambda sz: _load_font(p, int(sz * S), wght=400)
        bld = lambda sz: _load_font(p, int(sz * S), wght=600)
    elif fam == "dm-mono" and (ASSETS_FONTS_DIR / "DMMono-Regular.ttf").exists():
        p_reg = ASSETS_FONTS_DIR / "DMMono-Regular.ttf"
        p_bld = ASSETS_FONTS_DIR / "DMMono-Medium.ttf"
        reg = lambda sz: _load_font(p_reg, int(sz * S))
        bld = lambda sz: _load_font(p_bld, int(sz * S))
    elif fam == "ibm-plex-mono" and (ASSETS_FONTS_DIR / "IBMPlexMono-Regular.ttf").exists():
        p_reg = ASSETS_FONTS_DIR / "IBMPlexMono-Regular.ttf"
        p_bld = ASSETS_FONTS_DIR / "IBMPlexMono-SemiBold.ttf"
        reg = lambda sz: _load_font(p_reg, int(sz * S))
        bld = lambda sz: _load_font(p_bld, int(sz * S))
    else:
        reg = lambda sz: _load_font(FONT_MONO_TTC, int(sz * S), index=0)
        bld = lambda sz: _load_font(FONT_MONO_TTC, int(sz * S), index=1)

    return {
        "hdr": reg(12.0),
        "file": reg(13.0),
        "mono_sm": reg(11.5),
        "mono_xs": reg(10.8),
        "micro": reg(10.0),
        "card_bold": bld(13.0),
        "card_reg": reg(13.0),
    }


def _mix_rgb(
    fg: tuple[int, int, int],
    alpha: float,
    bg: tuple[int, int, int] = (8, 9, 12),
) -> tuple[int, int, int]:
    a = max(0.0, min(1.0, alpha))
    return (
        int(round(bg[0] + (fg[0] - bg[0]) * a)),
        int(round(bg[1] + (fg[1] - bg[1]) * a)),
        int(round(bg[2] + (fg[2] - bg[2]) * a)),
    )


def load_wav_stem(path: str | Path, target_samples: int, sr: int = SR) -> np.ndarray:
    """Decode any local audio file via FFmpeg into exact (target_samples, 2) float64."""
    raw = sp.check_output([
        "ffmpeg", "-v", "error", "-nostdin", "-i", str(path),
        "-ar", str(sr), "-ac", "2", "-f", "f32le", "pipe:1",
    ])
    arr = np.frombuffer(raw, "<f4").reshape(-1, 2).astype(np.float64)
    if len(arr) >= target_samples:
        return arr[:target_samples]
    out = np.zeros((target_samples, 2), dtype=np.float64)
    out[:len(arr)] = arr
    return out


def analyze_stems(
    stems: dict[str, np.ndarray],
    keys: list[str],
    n_frames: int,
    fps: int = 24,
    sr: int = SR,
    n_bins: int = 96,
) -> tuple[np.ndarray, np.ndarray]:
    """Compute per-frame normalized RMS envelopes (0..1) and live 96-bin
    log-frequency spectral ridge curves directly from real audio stems."""
    hop = sr / fps
    win = 4096
    hann = np.hanning(win)
    freqs = np.fft.rfftfreq(win, 1.0 / sr)
    edges = np.geomspace(34.0, 14500.0, n_bins + 1)
    bin_masks = []
    for i in range(n_bins):
        idx = np.where((freqs >= edges[i]) & (freqs < edges[i + 1]))[0]
        if len(idx) == 0:
            idx = np.array([int(np.argmin(np.abs(freqs - 0.5 * (edges[i] + edges[i + 1]))))])
        bin_masks.append(idx)

    sk = np.array([0.18, 0.64, 0.18])
    rms_raw = np.zeros((len(keys), n_frames), dtype=np.float64)
    ridges = np.zeros((len(keys), n_frames, n_bins), dtype=np.float64)

    for li, k in enumerate(keys):
        mono = stems[k].mean(axis=1)
        L = len(mono)
        for fi in range(n_frames):
            center = int(round((fi + 0.5) * hop))
            a = max(0, center - win // 2)
            b = min(L, a + win)
            seg = np.zeros(win, dtype=np.float64)
            seg[:b - a] = mono[a:b]
            rms_raw[li, fi] = math.sqrt(float(np.mean(seg * seg)) + 1e-18)
            spec = np.abs(np.fft.rfft(seg * hann)) / (win * 0.5)
            vals = np.array([
                float(0.55 * np.max(spec[idx]) + 0.45 * np.sqrt(np.mean(spec[idx] ** 2)))
                for idx in bin_masks
            ])
            ridges[li, fi] = np.convolve(np.pad(vals, 1, mode="edge"), sk, mode="valid")

    global_max = float(np.percentile(rms_raw, 99.5)) + 1e-9
    rms_norm = np.zeros_like(rms_raw)
    ridge_norm = np.zeros_like(ridges)

    for li in range(len(keys)):
        stem_p98 = float(np.percentile(rms_raw[li], 98.5)) + 1e-9
        scale = 0.55 * stem_p98 + 0.45 * global_max
        ratio = rms_raw[li] / (scale + 1e-9)
        db = 20.0 * np.log10(np.maximum(ratio, 1e-6))
        env = np.clip((db + 38.0) / 38.0, 0.0, 1.0)
        k3 = np.array([0.22, 0.56, 0.22])
        env = np.convolve(np.pad(env, 1, mode="edge"), k3, mode="valid")
        rel_db = 20.0 * np.log10(np.maximum(rms_raw[li] / stem_p98, 1e-6))
        gate = np.clip((rel_db + 42.0) / 14.0, 0.0, 1.0)
        rms_norm[li] = np.clip(env * gate, 0.0, 1.0)

        r_p98 = float(np.percentile(ridges[li], 98.0)) + 1e-9
        r = np.power(np.clip(ridges[li] / (r_p98 * 1.08), 0.0, 1.45), 0.72)
        for fi in range(n_frames):
            lo = max(0, fi - 1)
            hi = min(n_frames, fi + 2)
            avg = 0.60 * r[fi] + 0.40 * r[lo:hi].mean(axis=0)
            ridge_norm[li, fi] = avg * (0.14 + 0.86 * rms_norm[li, fi])
            if rms_norm[li, fi] < 0.03:
                ridge_norm[li, fi] *= rms_norm[li, fi] / 0.03

    return rms_norm, ridge_norm


def compute_typewriter_state(rms_norm: np.ndarray, fps: int = 24, thresh: float = 0.065) -> np.ndarray:
    """For each layer & frame, track elapsed seconds since the current active
    entrance began (drives the live typewriter text reveal)."""
    n_layers, n_frames = rms_norm.shape
    elapsed = np.zeros((n_layers, n_frames), dtype=np.float64)
    for li in range(n_layers):
        active_start: int | None = None
        off_run = 0
        for fi in range(n_frames):
            if rms_norm[li, fi] >= thresh:
                if active_start is None:
                    active_start = fi
                off_run = 0
                elapsed[li, fi] = (fi - active_start) / fps
            else:
                off_run += 1
                # Short dips (<0.8s) keep text typed out; genuine silences reset
                if active_start is not None and off_run < int(0.8 * fps):
                    elapsed[li, fi] = (fi - active_start) / fps
                else:
                    active_start = None
                    elapsed[li, fi] = 0.0
    return elapsed


def interp_track(t: float, track: list[tuple[float, float, float]]) -> tuple[float, float]:
    """Smoothstep interpolation across [(time_s, norm_x, norm_y), ...]."""
    if len(track) == 1 or t <= track[0][0]:
        return track[0][1], track[0][2]
    if t >= track[-1][0]:
        return track[-1][1], track[-1][2]
    for i in range(len(track) - 1):
        t0, x0, y0 = track[i]
        t1, x1, y1 = track[i + 1]
        if t0 <= t <= t1:
            u = (t - t0) / max(t1 - t0, 1e-6)
            u = u * u * (3.0 - 2.0 * u)
            return x0 + (x1 - x0) * u, y0 + (y1 - y0) * u
    return track[-1][1], track[-1][2]


def track_bright_object(
    frames_rgb: list[np.ndarray],
    init_xy: tuple[float, float],
    search_box: tuple[float, float] = (0.065, 0.11),
    smooth_sigma: float = 2.2,
) -> list[tuple[float, float]]:
    """Lightweight bounded luminance-centroid object tracker for bright moving
    subjects (e.g. luminous vessels, lights, highlights). Returns per-frame
    smoothed normalized (x, y) coordinates."""
    H, W = frames_rgb[0].shape[:2]
    raw_pts = []
    cx, cy = init_xy[0] * W, init_xy[1] * H
    rx, ry = search_box[0] * W, search_box[1] * H

    for fr in frames_rgb:
        x0 = max(0, int(round(cx - rx)))
        x1 = min(W, int(round(cx + rx)))
        y0 = max(0, int(round(cy - ry)))
        y1 = min(H, int(round(cy + ry)))
        sub = fr[y0:y1, x0:x1].astype(np.float64)
        lum = 0.299 * sub[:, :, 0] + 0.587 * sub[:, :, 1] + 0.114 * sub[:, :, 2]
        # Prefer compact local contrast peaks over uniform full-frame flash
        p_hi = np.percentile(lum, 96.5)
        p_med = np.percentile(lum, 50.0)
        if p_hi - p_med > 22.0:
            w = np.clip(lum - p_hi, 0.0, None) ** 2
            s = float(w.sum())
            if s > 1e-6:
                yy, xx = np.mgrid[y0:y1, x0:x1]
                nx = float((xx * w).sum() / s)
                ny = float((yy * w).sum() / s)
                # Bounded step prevents snapping onto background sky glare
                cx = 0.72 * cx + 0.28 * np.clip(nx, cx - 18.0, cx + 18.0)
                cy = 0.72 * cy + 0.28 * np.clip(ny, cy - 22.0, cy + 22.0)
        raw_pts.append((cx / W, cy / H))

    arr = np.array(raw_pts, dtype=np.float64)
    # Zero-phase Gaussian smoothing for fluid optical-tracker motion
    rad = int(math.ceil(smooth_sigma * 3))
    kx = np.arange(-rad, rad + 1, dtype=np.float64)
    kern = np.exp(-0.5 * (kx / smooth_sigma) ** 2)
    kern /= kern.sum()
    sx = np.convolve(np.pad(arr[:, 0], rad, mode="edge"), kern, mode="valid")
    sy = np.convolve(np.pad(arr[:, 1], rad, mode="edge"), kern, mode="valid")
    return list(zip(sx.tolist(), sy.tolist()))


def _sample_patch_rgb(arr: np.ndarray, cx: float, cy: float, half: int = 24) -> tuple[int, int, int]:
    H, W = arr.shape[:2]
    x0 = max(0, int(cx - half))
    x1 = min(W, int(cx + half))
    y0 = max(0, int(cy - half))
    y1 = min(H, int(cy + half))
    if x1 <= x0 or y1 <= y0:
        return (220, 226, 234)
    med = np.median(arr[y0:y1, x0:x1].reshape(-1, 3), axis=0)
    return (int(med[0]), int(med[1]), int(med[2]))


def _harmonize_ring_color(scene_rgb: tuple[int, int, int], override: tuple[int, int, int] | None) -> tuple[int, int, int]:
    """Lift local scene color into a luminous pastel-tinted ring tone."""
    if override is not None:
        return override
    r, g, b = scene_rgb
    # Lift toward luminous pale tint while keeping local hue harmony
    lr = int(min(255, r * 0.48 + 148))
    lg = int(min(255, g * 0.48 + 148))
    lb = int(min(255, b * 0.48 + 148))
    return (lr, lg, lb)


def _harmonize_card_tint(scene_rgb: tuple[int, int, int]) -> tuple[int, int, int]:
    """Blend local scene color into a subtle warm/cool dark frosted glass."""
    r, g, b = scene_rgb
    # Darken & retain ~32% of local background hue so card feels natively embedded
    return (
        int(round(18 + r * 0.30)),
        int(round(20 + g * 0.30)),
        int(round(24 + b * 0.30)),
    )


def _wrap_inline_runs(
    bold_prefix: str,
    body_text: str,
    max_w_px: int,
    font_bold: ImageFont.FreeTypeFont,
    font_reg: ImageFont.FreeTypeFont,
    visible_chars: int,
) -> tuple[list[list[tuple[str, bool]]], int]:
    """Word-wrap `bold_prefix + body_text` at full length first (preventing
    reflow jumping during typewriter reveal!), then clip to `visible_chars`."""
    full_prefix = bold_prefix
    full_text = full_prefix + body_text
    prefix_len = len(full_prefix)

    # Tokenize keeping spaces attached so word wrap is stable across frames
    tokens: list[tuple[str, int, int]] = []
    pos = 0
    for word in full_text.split(" "):
        if pos > 0:
            tokens.append((" ", pos - 1, pos))
        tokens.append((word, pos, pos + len(word)))
        pos += len(word) + 1

    # Measure using monospace character width (exact per-substring measurement)
    def text_w(s: str, is_bold: bool) -> float:
        f = font_bold if is_bold else font_reg
        return float(f.getlength(s))

    def seg_w(start_i: int, end_i: int) -> float:
        w = 0.0
        if start_i < prefix_len:
            b_end = min(end_i, prefix_len)
            w += text_w(full_text[start_i:b_end], True)
        if end_i > prefix_len:
            r_start = max(start_i, prefix_len)
            w += text_w(full_text[r_start:end_i], False)
        return w

    lines_ranges: list[tuple[int, int]] = []
    cur_start = 0
    cur_end = 0
    for tok, s_i, e_i in tokens:
        if cur_end == cur_start and tok == " ":
            cur_start = e_i
            cur_end = e_i
            continue
        cand_w = seg_w(cur_start, e_i)
        if cand_w <= max_w_px or cur_end == cur_start:
            cur_end = e_i
        else:
            lines_ranges.append((cur_start, cur_end))
            if tok == " ":
                cur_start = e_i
                cur_end = e_i
            else:
                cur_start = s_i
                cur_end = e_i
    if cur_end > cur_start:
        lines_ranges.append((cur_start, cur_end))

    # Clip wrapped lines to visible_chars without changing line count or card height
    rendered_lines: list[list[tuple[str, bool]]] = []
    max_line_w = 0
    for l_start, l_end in lines_ranges:
        max_line_w = max(max_line_w, int(math.ceil(seg_w(l_start, l_end))))
        vis_end = min(l_end, visible_chars)
        runs: list[tuple[str, bool]] = []
        if vis_end > l_start:
            if l_start < prefix_len:
                b_end = min(vis_end, prefix_len)
                runs.append((full_text[l_start:b_end], True))
            if vis_end > prefix_len:
                r_start = max(l_start, prefix_len)
                runs.append((full_text[r_start:vis_end], False))
        rendered_lines.append(runs)

    return rendered_lines, max_line_w


def _nearest_rect_point(cx: float, cy: float, rect: tuple[float, float, float, float]) -> tuple[float, float]:
    """Find the cleanest anchor point on the card's perimeter facing (cx, cy)."""
    x0, y0, x1, y1 = rect
    mx, my = 0.5 * (x0 + x1), 0.5 * (y0 + y1)
    dx, dy = cx - mx, cy - my
    hw, hh = max(1.0, 0.5 * (x1 - x0)), max(1.0, 0.5 * (y1 - y0))
    # Intersect ray from card center toward object center with padded rectangle
    tx = hw / max(abs(dx), 1e-6)
    ty = hh / max(abs(dy), 1e-6)
    t = min(tx, ty)
    px = mx + dx * t
    py = my + dy * t
    # Pull slightly inward from corners so leader meets a flat edge cleanly
    margin = 10.0
    if abs(px - x0) < 1.0 or abs(px - x1) < 1.0:
        py = max(y0 + margin, min(y1 - margin, py))
    else:
        px = max(x0 + margin, min(x1 - margin, px))
    return px, py


def _resolve_card_overlaps(cards: list[dict], W: int, VH: int, pad: float = 16.0):
    """Circle-aware and card-aware iterative layout solver. Keeps every floating
    card clear of every other card, every active object circle, and frame edges."""
    circle_pad = 16.0
    card_pad = 12.0

    for _ in range(18):
        moved = False
        # 1. Push cards out of every active object circle (own circle + neighbor circles)
        for c in cards:
            x0, y0, x1, y1 = c["rect"]
            cw, ch = x1 - x0, y1 - y0
            for other in cards:
                ocx, ocy = other["cx"], other["cy"]
                orad = other["radius"] * (0.94 + 0.14 * other["lvl"]) + circle_pad
                # Closest point on card rectangle to circle center
                qx = max(x0, min(ocx, x1))
                qy = max(y0, min(ocy, y1))
                dx = qx - ocx
                dy = qy - ocy
                dist = math.hypot(dx, dy)
                if dist < orad:
                    # Push card cleanly away along vector from circle center to card center
                    mcx, mcy = 0.5 * (x0 + x1), 0.5 * (y0 + y1)
                    vx, vy = mcx - ocx, mcy - ocy
                    vlen = math.hypot(vx, vy)
                    if vlen < 1e-4:
                        vx, vy, vlen = (1.0 if mcx < W * 0.5 else -1.0), -1.0, 1.414
                    push = (orad - dist) + 4.0
                    nx0 = x0 + (vx / vlen) * push
                    ny0 = y0 + (vy / vlen) * push
                    x0, y0, x1, y1 = nx0, ny0, nx0 + cw, ny0 + ch
                    c["rect"] = (x0, y0, x1, y1)
                    moved = True

        # 2. Separate overlapping cards cleanly
        for i in range(len(cards)):
            for j in range(i + 1, len(cards)):
                a = cards[i]
                b = cards[j]
                ax0, ay0, ax1, ay1 = a["rect"]
                bx0, by0, bx1, by1 = b["rect"]
                if ax0 - card_pad < bx1 and ax1 + card_pad > bx0 and ay0 - card_pad < by1 and ay1 + card_pad > by0:
                    cy_a = 0.5 * (ay0 + ay1)
                    cy_b = 0.5 * (by0 + by1)
                    overlap_y = (min(ay1, by1) - max(ay0, by0)) + card_pad + 2.0
                    shift = 0.5 * overlap_y
                    if cy_a <= cy_b:
                        a["rect"] = (ax0, ay0 - shift, ax1, ay1 - shift)
                        b["rect"] = (bx0, by0 + shift, bx1, by1 + shift)
                    else:
                        a["rect"] = (ax0, ay0 + shift, ax1, ay1 + shift)
                        b["rect"] = (bx0, by0 - shift, bx1, by1 - shift)
                    moved = True

        # 3. Clamp inside frame bounds
        for c in cards:
            x0, y0, x1, y1 = c["rect"]
            cw, ch = x1 - x0, y1 - y0
            x0 = max(pad, min(W - pad - cw, x0))
            y0 = max(pad, min(VH - pad - ch, y0))
            c["rect"] = (x0, y0, x0 + cw, y0 + ch)
        if not moved:
            break


def render_video_overlay(
    frame_img: Image.Image,
    frame_np: np.ndarray,
    layers_meta: list[dict],
    fi: int,
    fps: int,
    rms_norm: np.ndarray,
    elapsed_s: np.ndarray,
    fonts_2x: dict[str, ImageFont.FreeTypeFont],
    resolved_positions: list[tuple[float, float]],
    type_cps: float = 68.0,
) -> tuple[Image.Image, list[tuple[int, int, int]]]:
    """Composite object-locked single tinted circles, center hollow dots,
    straight white leader lines, and frosted scene-tinted rounded monospace
    label cards directly onto `frame_img`."""
    W, VH = frame_img.size
    S = 2
    U = max(1.0, W / 1280.0)
    SU = S * U
    base_rgba = frame_img.convert("RGBA")
    # Pre-blur one copy of the video frame once for authentic frosted glass cards
    blurred_frame = frame_img.filter(ImageFilter.GaussianBlur(radius=9 * U)).convert("RGBA")

    ring_colors_out: list[tuple[int, int, int]] = []
    active_cards: list[dict] = []

    card_max_text_w = int(round(262 * SU))
    pad_x = int(round(13 * SU))
    pad_y = int(round(10 * SU))
    line_h = int(round(18.5 * SU))

    for li, meta in enumerate(layers_meta):
        lvl = float(rms_norm[li, fi])
        nx, ny = resolved_positions[li]
        cx, cy = nx * W, ny * VH
        scene_rgb = _sample_patch_rgb(frame_np, cx, cy, half=24)
        ring_rgb = _harmonize_ring_color(scene_rgb, meta.get("ring_color"))
        ring_colors_out.append(ring_rgb)

        if lvl < 0.045:
            continue

        # Smooth fade opacity for entrance/exit (always readable once active)
        vis_alpha = float(np.clip((lvl - 0.045) / 0.14, 0.0, 1.0))
        vis_alpha = vis_alpha * vis_alpha * (3.0 - 2.0 * vis_alpha)

        # Typewriter character count synced to real audio layer entrance
        prefix = f"{meta['object_label']}: "
        body = meta["card_text"]
        full_len = len(prefix) + len(body)
        el = float(elapsed_s[li, fi])
        vis_chars = max(len(prefix), min(full_len, int(len(prefix) + el * type_cps)))

        lines, measured_w = _wrap_inline_runs(
            prefix, body, card_max_text_w, fonts_2x["card_bold"], fonts_2x["card_reg"], vis_chars
        )
        card_w = (measured_w + 2 * pad_x) / S
        card_h = (len(lines) * line_h + 2 * pad_y - int(round(3 * SU))) / S

        # Card position: explicit normalized center/top-left or offset from object
        if "card_pos" in meta and meta["card_pos"] is not None:
            cpx, cpy = meta["card_pos"]
            x0 = cpx * W
            y0 = cpy * VH
        else:
            ox, oy = meta.get("card_offset") or (0.14, -0.09)
            x0 = cx + ox * W - 0.5 * card_w
            y0 = cy + oy * VH - 0.5 * card_h

        margin = 14.0 * U
        x0 = max(margin, min(W - margin - card_w, x0))
        y0 = max(margin, min(VH - margin - card_h, y0))

        active_cards.append({
            "li": li,
            "cx": cx,
            "cy": cy,
            "lvl": lvl,
            "vis_alpha": vis_alpha,
            "radius": float(meta.get("radius", 46)) * U,
            "ring_rgb": ring_rgb,
            "lines": lines,
            "rect": (x0, y0, x0 + card_w, y0 + card_h),
        })

    _resolve_card_overlaps(active_cards, W, VH, pad=14.0 * U)

    # 1. Paste frosted scene-tinted rounded cards onto base_rgba (at 1x for speed,
    #    using 2x antialiased rounded mask for razor-sharp corners)
    for c in active_cards:
        x0, y0, x1, y1 = c["rect"]
        ix0, iy0, ix1, iy1 = int(round(x0)), int(round(y0)), int(round(x1)), int(round(y1))
        cw, ch = max(4, ix1 - ix0), max(4, iy1 - iy0)
        va = c["vis_alpha"]

        # Sample scene behind card for a subtle adaptive frosted-glass tint
        bg_rgb = _sample_patch_rgb(frame_np, 0.5 * (x0 + x1), 0.5 * (y0 + y1), half=36)
        tint_rgb = _harmonize_card_tint(bg_rgb)

        # Crop blurred backdrop & tint it cleanly
        patch = blurred_frame.crop((ix0, iy0, ix1, iy1))
        tint_layer = Image.new("RGBA", (cw, ch), (*tint_rgb, int(round(168 * va))))
        frosted = Image.alpha_composite(patch, tint_layer)

        # Antialiased 2x rounded mask (scaled radius = 8px * U)
        mask_2x = Image.new("L", (cw * 2, ch * 2), 0)
        mdraw = ImageDraw.Draw(mask_2x)
        mdraw.rounded_rectangle([0, 0, cw * 2 - 1, ch * 2 - 1], radius=int(round(16 * U)), fill=int(round(238 * va)))
        mask = mask_2x.resize((cw, ch), Image.Resampling.BILINEAR)
        frosted.putalpha(mask)
        base_rgba.alpha_composite(frosted, dest=(ix0, iy0))

    # 2. Draw crisp 2x supersampled object-locked rings, center dots, straight white
    #    leader lines, and crisp monospace bold+regular card typography
    vec_2x = Image.new("RGBA", (W * S, VH * S), (0, 0, 0, 0))
    vdraw = ImageDraw.Draw(vec_2x, "RGBA")

    for c in active_cards:
        cx, cy = c["cx"], c["cy"]
        lvl = c["lvl"]
        va = c["vis_alpha"]
        # Gentle serene optical breathing driven by actual stem RMS
        r = c["radius"] * (0.94 + 0.14 * lvl)
        cx_s, cy_s, r_s = cx * S, cy * S, r * S
        rr, rg, rb = c["ring_rgb"]

        # Single crisp object-locked circle
        ring_alpha = int(round((145 + 95 * lvl) * va))
        # Subtle shadow pass for clarity on bright water/snow/mist
        vdraw.ellipse(
            [cx_s - r_s, cy_s - r_s + SU, cx_s + r_s, cy_s + r_s + SU],
            outline=(0, 0, 0, int(ring_alpha * 0.30)),
            width=max(1, int(round(2.2 * SU))),
        )
        vdraw.ellipse(
            [cx_s - r_s, cy_s - r_s, cx_s + r_s, cy_s + r_s],
            outline=(rr, rg, rb, ring_alpha),
            width=max(1, int(round(1.65 * SU))),
        )

        # Straight crisp white leader line from center anchor dot to nearest card edge
        lx, ly = _nearest_rect_point(cx, cy, c["rect"])
        lx_s, ly_s = lx * S, ly * S
        dot_r = 4.4 * SU
        # Start leader line cleanly on the outer edge of the center hollow dot
        ang = math.atan2(ly_s - cy_s, lx_s - cx_s)
        sx_s = cx_s + (dot_r + 0.5 * SU) * math.cos(ang)
        sy_s = cy_s + (dot_r + 0.5 * SU) * math.sin(ang)

        line_alpha = int(round(235 * va))
        vdraw.line([(sx_s, sy_s + SU), (lx_s, ly_s + SU)], fill=(0, 0, 0, int(line_alpha * 0.32)), width=max(1, int(round(2.4 * SU))))
        vdraw.line([(sx_s, sy_s), (lx_s, ly_s)], fill=(255, 255, 255, line_alpha), width=max(1, int(round(1.65 * SU))))

        # Center hollow anchor dot (○) locked right onto the object
        vdraw.ellipse(
            [cx_s - dot_r, cy_s - dot_r, cx_s + dot_r, cy_s + dot_r],
            fill=(rr, rg, rb, int(round(95 * va))),
            outline=(255, 255, 255, int(round(248 * va))),
            width=max(1, int(round(1.9 * SU))),
        )

        # Card typography: Bold lead-in + Regular inline monospace
        x0, y0, _, _ = c["rect"]
        ty = y0 * S + pad_y
        txt_alpha = int(round(246 * va))
        body_alpha = int(round(228 * va))
        for runs in c["lines"]:
            tx = x0 * S + pad_x
            for seg_text, is_bold in runs:
                font = fonts_2x["card_bold"] if is_bold else fonts_2x["card_reg"]
                col = (255, 255, 255, txt_alpha) if is_bold else (238, 243, 248, body_alpha)
                vdraw.text((tx, ty), seg_text, font=font, fill=col)
                tx += float(font.getlength(seg_text))
            ty += line_h

    vec_1x = vec_2x.resize((W, VH), Image.Resampling.BILINEAR)
    out = Image.alpha_composite(base_rgba, vec_1x).convert("RGB")
    return out, ring_colors_out


def render_sound_deck(
    width: int,
    deck_h: int,
    scene_title: str,
    layers_meta: list[dict],
    ring_colors: list[tuple[int, int, int]],
    fi: int,
    n_frames: int,
    duration: float,
    fps: int,
    rms_norm: np.ndarray,
    ridge_norm: np.ndarray,
    fonts_2x: dict[str, ImageFont.FreeTypeFont],
    scale: int = 2,
) -> Image.Image:
    """Render the extended obsidian bottom sound deck directly underneath the
    unobscured picture (active .wav roster + live stacked wireframe spectrum + ARC)."""
    S = scale
    U = max(1.0, width / 1280.0)
    SU = S * U
    W, H = width * S, deck_h * S
    BG = (8, 9, 12)
    img = Image.new("RGB", (W, H), BG)
    draw = ImageDraw.Draw(img)

    # Top hairline separator seam
    draw.line([(0, 0), (W, 0)], fill=_mix_rgb((255, 255, 255), 0.22), width=max(1, int(round(SU))))

    t = fi / fps
    pad_x = int(round(28 * SU))
    header_y = int(round(13 * SU))

    active_cnt = int(np.sum(rms_norm[:, fi] > 0.08))
    draw.text((pad_x, header_y), f"Sound layers · {scene_title}", font=fonts_2x["hdr"], fill=(138, 150, 166))
    status_txt = f"{t:05.2f}s / {duration:05.2f}s  ·  {active_cnt} / {len(layers_meta)} active"
    sb = draw.textbbox((0, 0), status_txt, font=fonts_2x["hdr"])
    draw.text((W - pad_x - (sb[2] - sb[0]), header_y), status_txt, font=fonts_2x["hdr"], fill=(214, 224, 236))

    sep_y = int(round(38 * SU))
    draw.line([(pad_x, sep_y), (W - pad_x, sep_y)], fill=_mix_rgb((255, 255, 255), 0.10), width=max(1, int(round(SU))))

    split_x = int(W * 0.505)
    draw.line([(split_x, sep_y + 10 * SU), (split_x, H - 18 * SU)], fill=_mix_rgb((255, 255, 255), 0.10), width=max(1, int(round(SU))))

    # --- LEFT COLUMN: Real-Time Sound File Roster ---
    n_layers = len(layers_meta)
    roster_top = sep_y + 14 * SU
    roster_bot = H - 18 * SU
    row_h = (roster_bot - roster_top) / n_layers

    col_idx_x = pad_x
    col_dot_x = pad_x + 25 * SU
    col_file_x = pad_x + 41 * SU
    col_meter_w = 42 * SU
    col_meter_x = split_x - 22 * SU - col_meter_w
    col_tag_right = col_meter_x - 14 * SU

    for li, meta in enumerate(layers_meta):
        lvl = float(rms_norm[li, fi])
        cy = roster_top + (li + 0.5) * row_h
        is_on = lvl > 0.07
        row_bg = BG
        rc = ring_colors[li] if li < len(ring_colors) else (240, 246, 255)

        if lvl > 0.12:
            row_bg = _mix_rgb((255, 255, 255), 0.055 * lvl, BG)
            draw.rounded_rectangle(
                [pad_x - 8 * SU, cy - row_h * 0.43, split_x - 12 * SU, cy + row_h * 0.43],
                radius=int(round(4 * SU)),
                fill=row_bg,
            )

        draw.text((col_idx_x, cy - 7 * SU), meta["idx"], font=fonts_2x["mono_sm"],
                  fill=_mix_rgb((220, 232, 246), 0.30 + 0.68 * lvl, row_bg))

        # Status dot tinted to match that object's scene-harmonized ring above
        dr = 3.2 * SU
        if is_on:
            draw.ellipse([col_dot_x - dr, cy - dr, col_dot_x + dr, cy + dr],
                         fill=_mix_rgb(rc, 0.48 + 0.52 * lvl, row_bg))
        else:
            draw.ellipse([col_dot_x - dr, cy - dr, col_dot_x + dr, cy + dr],
                         outline=_mix_rgb((130, 142, 158), 0.42, row_bg), width=max(1, int(round(SU))))

        fn_col = _mix_rgb((244, 248, 252), 0.34 + 0.66 * (lvl ** 0.68), row_bg) if is_on else _mix_rgb((150, 162, 178), 0.36, row_bg)
        draw.text((col_file_x, cy - 8 * SU), meta["filename"], font=fonts_2x["file"], fill=fn_col)

        tag = meta["tag"]
        tb = draw.textbbox((0, 0), tag, font=fonts_2x["mono_xs"])
        tw = tb[2] - tb[0]
        tag_col = _mix_rgb((176, 190, 208), 0.28 + 0.65 * lvl, row_bg)
        draw.text((col_tag_right - tw, cy - 6.5 * SU), tag, font=fonts_2x["mono_xs"], fill=tag_col)

        my = cy
        draw.line([(col_meter_x, my), (col_meter_x + col_meter_w, my)],
                  fill=_mix_rgb((255, 255, 255), 0.12, row_bg), width=max(1, int(round(2 * SU))))
        if lvl > 0.02:
            fill_w = max(2 * SU, col_meter_w * lvl)
            draw.line([(col_meter_x, my), (col_meter_x + fill_w, my)],
                      fill=_mix_rgb(rc, 0.45 + 0.55 * lvl, row_bg), width=max(1, int(round(2 * SU))))

    # --- RIGHT COLUMN: Live Stacked Wireframe Spectrum + ARC Timeline ---
    rx0 = split_x + 24 * SU
    rx1 = W - pad_x
    ridge_top = sep_y + 30 * SU
    ridge_bot = H - 76 * SU
    ridge_span_h = ridge_bot - ridge_top
    n_bins = ridge_norm.shape[2]
    xs = np.linspace(rx0 + 26 * SU, rx1, n_bins)

    draw.text((rx0, sep_y + 8 * SU), "Live spectrum by layer · 34 Hz – 14.5 kHz", font=fonts_2x["micro"], fill=(116, 128, 144))

    max_amp_px = 34 * SU
    for li in range(n_layers):
        frac = li / max(n_layers - 1, 1)
        base_y = ridge_top + 38 * SU + frac * (ridge_span_h - 42 * SU)
        lvl = float(rms_norm[li, fi])
        vals = ridge_norm[li, fi]
        rc = ring_colors[li] if li < len(ring_colors) else (248, 251, 255)

        taper = np.sin(np.linspace(0.0, math.pi, n_bins)) ** 0.45
        ys = base_y - vals * taper * max_amp_px
        pts = list(zip(xs.tolist(), ys.tolist()))

        occ_col = _mix_rgb((18, 22, 30), 0.55 * lvl, BG)
        poly = [(xs[0], base_y + 2 * SU)] + pts + [(xs[-1], base_y + 2 * SU)]
        draw.polygon(poly, fill=occ_col)
        draw.line([(xs[0], base_y), (xs[-1], base_y)], fill=_mix_rgb((255, 255, 255), 0.08), width=max(1, int(round(SU))))

        stroke_col = _mix_rgb(_mix_rgb(rc, 0.35, (255, 255, 255)), 0.18 + 0.82 * (lvl ** 0.65), BG)
        stroke_w = max(1, int(round((0.95 + 0.65 * lvl) * SU)))
        draw.line(pts, fill=stroke_col, width=stroke_w)

        draw.text((rx0, base_y - 6 * SU), layers_meta[li]["idx"], font=fonts_2x["micro"],
                  fill=_mix_rgb((205, 218, 232), 0.24 + 0.72 * lvl, BG))

    # Minimal Composition Timeline Arc + Playhead
    arc_top = H - 60 * SU
    arc_bot = H - 20 * SU
    arc_x0 = rx0 + 26 * SU
    arc_x1 = rx1
    arc_w = arc_x1 - arc_x0
    draw.line([(rx0, arc_top - 8 * SU), (rx1, arc_top - 8 * SU)], fill=_mix_rgb((255, 255, 255), 0.10), width=max(1, int(round(SU))))
    draw.text((rx0, arc_top + 11 * SU), "Arc", font=fonts_2x["micro"], fill=(116, 128, 144))

    strip_h = (arc_bot - arc_top) / n_layers
    px_x = arc_x0 + (fi / max(n_frames - 1, 1)) * arc_w
    seg_n = 110
    seg_frames = np.linspace(0, n_frames - 1, seg_n).astype(int)
    for li in range(n_layers):
        sy = arc_top + (li + 0.5) * strip_h
        draw.line([(arc_x0, sy), (arc_x1, sy)], fill=_mix_rgb((255, 255, 255), 0.07), width=max(1, int(round(SU))))
        for si in range(seg_n - 1):
            v = float(rms_norm[li, seg_frames[si]])
            if v < 0.06:
                continue
            x_a = arc_x0 + (si / (seg_n - 1)) * arc_w
            x_b = arc_x0 + ((si + 1) / (seg_n - 1)) * arc_w
            is_past = x_a <= px_x
            al = (0.18 + 0.72 * v) * (1.0 if is_past else 0.36)
            draw.line([(x_a, sy), (x_b, sy)], fill=_mix_rgb((244, 248, 255), al, BG), width=max(1, int(round(1.6 * SU))))

    draw.line([(px_x, arc_top - 3 * SU), (px_x, arc_bot + 3 * SU)], fill=(250, 252, 255), width=max(1, int(round(1.4 * SU))))
    pr = 2.6 * SU
    draw.ellipse([px_x - pr, arc_top - 3 * SU - pr, px_x + pr, arc_top - 3 * SU + pr], fill=(255, 255, 255))

    return img.resize((width, deck_h), Image.Resampling.BILINEAR)


def render_breakdown(
    *,
    scene_title: str,
    media_path: str | Path,
    audio_master_path: str | Path,
    output_mp4_path: str | Path,
    stems: dict[str, np.ndarray],
    layers_meta: list[dict[str, Any]],
    fps: int = 24,
    deck_h: int = 320,
    font_family: str = "geist-mono",
    duration: float | None = None,
    size: tuple[int, int] | None = None,
    per_frame_tracks: dict[str, list[tuple[float, float]]] | None = None,
    preview_frames: list[tuple[int, str | Path]] | None = None,
    preview_only: bool = False,
    crf: int = 19,
) -> None:
    """Render a full real-time object-locked sound breakdown video (or preview PNGs)."""
    media_path = Path(media_path)
    output_mp4_path = Path(output_mp4_path)
    output_mp4_path.parent.mkdir(parents=True, exist_ok=True)
    deck_h = max(2, int(deck_h) - (int(deck_h) % 2))
    is_still = media_path.suffix.lower() in (".jpg", ".jpeg", ".png", ".webp")

    if is_still:
        still_im = Image.open(media_path).convert("RGB")
        if size is not None and still_im.size != size:
            still_im = still_im.resize(size, Image.Resampling.LANCZOS)
        W, VH = still_im.size
        W -= W % 2
        VH -= VH % 2
        if still_im.size != (W, VH):
            still_im = still_im.resize((W, VH), Image.Resampling.LANCZOS)
        still_np = np.array(still_im)
        if duration is None:
            first_stem = next(iter(stems.values()))
            duration = len(first_stem) / SR
        n_frames = int(round(duration * fps))
        frames_im = None
        frames_np = None
    else:
        probe = json.loads(sp.check_output([
            "ffprobe", "-v", "error", "-select_streams", "v:0",
            "-show_entries", "stream=width,height,nb_frames,duration",
            "-of", "json", str(media_path),
        ]))
        vst = probe["streams"][0]
        W, VH = int(vst["width"]), int(vst["height"])
        W -= W % 2
        VH -= VH % 2
        vf = f"fps={fps},scale={W}:{VH}:flags=lanczos"
        raw = sp.check_output([
            "ffmpeg", "-v", "error", "-nostdin", "-i", str(media_path),
            "-vf", vf,
            "-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1",
        ])
        fb = W * VH * 3
        n_frames = len(raw) // fb
        if duration is None:
            duration = n_frames / fps
        frames_np = [np.frombuffer(raw[i * fb:(i + 1) * fb], np.uint8).reshape(VH, W, 3) for i in range(n_frames)]
        frames_im = [Image.fromarray(a, mode="RGB") for a in frames_np]
        still_im = None
        still_np = None

    keys = [m["key"] for m in layers_meta]
    rms_norm, ridge_norm = analyze_stems(stems, keys, n_frames, fps=fps)
    elapsed_s = compute_typewriter_state(rms_norm, fps=fps)
    ui_scale = max(1.0, W / 1280.0)
    fonts_2x = build_fonts(scale=2.0 * ui_scale, font_family=font_family)
    per_frame_tracks = per_frame_tracks or {}

    def make_frame(fi: int) -> Image.Image:
        t = fi / fps
        f_im = still_im if is_still else frames_im[fi]
        f_np = still_np if is_still else frames_np[fi]
        assert f_im is not None and f_np is not None

        positions: list[tuple[float, float]] = []
        for m in layers_meta:
            k = m["key"]
            if k in per_frame_tracks:
                positions.append(per_frame_tracks[k][fi])
            else:
                positions.append(interp_track(t, m["track"]))

        top_comp, ring_colors = render_video_overlay(
            f_im, f_np, layers_meta, fi, fps, rms_norm, elapsed_s, fonts_2x, positions
        )
        deck = render_sound_deck(
            W, deck_h, scene_title, layers_meta, ring_colors,
            fi, n_frames, duration, fps, rms_norm, ridge_norm, fonts_2x, scale=2,
        )
        canvas = Image.new("RGB", (W, VH + deck_h), (8, 9, 12))
        canvas.paste(top_comp, (0, 0))
        canvas.paste(deck, (0, VH))
        return canvas

    preview_map = {fi: Path(p) for fi, p in (preview_frames or [])}
    if preview_only:
        if not preview_map:
            mid = n_frames // 2
            default_out = output_mp4_path.with_suffix(".preview.png")
            preview_map = {mid: default_out}
        for fi, out_p in preview_map.items():
            fi_clamped = max(0, min(n_frames - 1, fi))
            out_p.parent.mkdir(parents=True, exist_ok=True)
            make_frame(fi_clamped).save(out_p)
            print("Saved preview:", out_p)
        return

    cmd = [
        "ffmpeg", "-y", "-v", "error", "-nostdin",
        "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{W}x{VH + deck_h}", "-r", str(fps), "-i", "pipe:0",
        "-i", str(audio_master_path),
        "-map", "0:v:0", "-map", "1:a:0",
        "-c:v", "libx264", "-preset", "medium", "-crf", str(crf), "-pix_fmt", "yuv420p", "-color_range", "tv",
        "-c:a", "aac", "-b:a", "256k", "-ar", str(SR), "-ac", "2",
        "-movflags", "+faststart",
    ]
    if is_still:
        cmd.extend(["-t", f"{duration:.3f}"])
    cmd.append(str(output_mp4_path))

    proc = sp.Popen(cmd, stdin=sp.PIPE)
    assert proc.stdin is not None
    for fi in range(n_frames):
        im = make_frame(fi)
        if fi in preview_map:
            preview_map[fi].parent.mkdir(parents=True, exist_ok=True)
            im.save(preview_map[fi])
        proc.stdin.write(im.tobytes())
    proc.stdin.close()
    assert proc.wait() == 0, f"ffmpeg failed encoding {output_mp4_path}"
    print("Encoded:", output_mp4_path)


def run_from_json(spec_path: Path, preview_only: bool = False) -> None:
    """CLI entrypoint: load a JSON breakdown spec and render MP4 or previews."""
    spec = json.loads(spec_path.read_text())
    base = spec_path.parent
    fps = int(spec.get("fps", 24))
    duration = spec.get("duration")
    media_path = (base / spec["media"]).resolve()
    audio_path = (base / spec["audio_master"]).resolve()
    out_path = (base / spec["output"]).resolve()

    if duration is None:
        probe = json.loads(sp.check_output([
            "ffprobe", "-v", "error", "-show_entries", "format=duration",
            "-of", "json", str(audio_path),
        ]))
        duration = float(probe["format"]["duration"])
    target_samples = int(round(duration * SR))

    stems: dict[str, np.ndarray] = {}
    layers_meta: list[dict[str, Any]] = []
    for idx, layer in enumerate(spec["layers"], start=1):
        key = layer["key"]
        stem_path = (base / layer["stem_audio"]).resolve()
        stems[key] = load_wav_stem(stem_path, target_samples)
        layers_meta.append({
            "key": key,
            "idx": layer.get("idx", f"{idx:02d}"),
            "object_label": layer["object_label"],
            "card_text": layer["card_text"],
            "filename": layer["filename"],
            "tag": layer.get("tag", ""),
            "radius": float(layer.get("radius", 46)),
            "track": [tuple(pt) for pt in layer["track"]],
            "card_pos": tuple(layer["card_pos"]) if layer.get("card_pos") else None,
            "card_offset": tuple(layer["card_offset"]) if layer.get("card_offset") else None,
            "ring_color": tuple(layer["ring_color"]) if layer.get("ring_color") else None,
        })

    previews = None
    if spec.get("previews"):
        previews = [(int(p["frame"]), (base / p["path"]).resolve()) for p in spec["previews"]]

    render_breakdown(
        scene_title=spec["title"],
        media_path=media_path,
        audio_master_path=audio_path,
        output_mp4_path=out_path,
        stems=stems,
        layers_meta=layers_meta,
        fps=fps,
        deck_h=int(spec.get("deck_height", 320)),
        font_family=spec.get("font_family", "geist-mono"),
        duration=duration,
        preview_frames=previews,
        preview_only=preview_only,
    )


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description="Render object-locked real-time sound breakdown video.")
    ap.add_argument("--spec", type=Path, required=True, help="Path to JSON breakdown spec.")
    ap.add_argument("--preview", action="store_true", help="Render preview PNG frames only.")
    args = ap.parse_args()
    run_from_json(args.spec, preview_only=args.preview)
