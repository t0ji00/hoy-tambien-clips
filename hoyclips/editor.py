"""Agente 4: Corte y edición vertical 9:16 (1080x1920) con portada y marca."""
from __future__ import annotations

import hashlib
import json
import os
import re
import subprocess
import tempfile
import textwrap
from pathlib import Path

from .clipper import ClipCandidate, classify_hook_style, probe_duration, transcribe_clip_srt
from .config import LOGS_DIR, ROOT, RunLogger, Settings, find_bin
from .copyright_check import analyze_audio_copyright_risk
from .voice import synthesize_voiceover
from .effects import apply_zoom_and_marks, has_effects, layout_filter, normalize_effects, probe_dims


def _escape_drawtext(text: str) -> str:
    return (
        text.replace("\\", "\\\\")
        .replace(":", "\\:")
        .replace("'", "\\'")
        .replace("%", "\\%")
    )


def _find_font() -> str | None:
    candidates = [
        str(ROOT / "marca" / "fuentes" / "Poppins-ExtraBold.ttf"),
        "/System/Library/Fonts/Supplemental/Arial Bold.ttf",
        "/System/Library/Fonts/Helvetica.ttc",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ]
    for c in candidates:
        if Path(c).exists():
            return c
    return None


def _ffmpeg_has_filter(ffmpeg: str, name: str) -> bool:
    try:
        proc = subprocess.run([ffmpeg, "-hide_banner", "-filters"], capture_output=True, text=True, timeout=10)
        return f" {name} " in proc.stdout
    except Exception:
        return False


def _make_badge_png(text: str, out_path: Path) -> bool:
    """Crea un badge PNG transparente con Pillow (compatible con ffmpeg sin drawtext)."""
    try:
        from PIL import Image, ImageDraw, ImageFont
    except ImportError:
        return False
    font_path = _find_font()
    font = ImageFont.truetype(font_path, 34) if font_path else ImageFont.load_default()
    dummy = Image.new("RGBA", (10, 10), (0, 0, 0, 0))
    dd = ImageDraw.Draw(dummy)
    bbox = dd.textbbox((0, 0), text, font=font)
    tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
    pad_x, pad_y = 28, 16
    img = Image.new("RGBA", (tw + pad_x * 2, th + pad_y * 2), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)
    draw.rounded_rectangle(
        (0, 0, img.width - 1, img.height - 1),
        radius=20,
        fill=(12, 13, 16, 200),
        outline=(255, 255, 255, 90),
        width=2,
    )
    draw.text((pad_x, pad_y - bbox[1]), text, font=font, fill=(255, 255, 255, 255))
    img.save(out_path)
    return True


def _make_hook_caption_png(text: str, out_path: Path, max_width: int = 940) -> bool:
    """Gancho superior: tarjeta amarilla de la marca con texto negro en Poppins Black."""
    clean = (text or "").strip()
    if not clean:
        return False
    try:
        from PIL import Image, ImageDraw, ImageFilter, ImageFont
    except ImportError:
        return False
    black = ROOT / "marca" / "fuentes" / "Poppins-Black.ttf"

    def _font(sz: int):
        fp = str(black) if black.exists() else _find_font()
        return ImageFont.truetype(fp, sz) if fp else ImageFont.load_default()

    words = clean.upper().split()
    dd = ImageDraw.Draw(Image.new("RGBA", (10, 10)))
    pad_x, pad_y = 40, 26
    inner = max_width - pad_x * 2
    size = 62
    while True:
        font = _font(size)
        lines: list[str] = [""]
        for w in words:
            trial = (lines[-1] + " " + w).strip()
            if lines[-1] and dd.textlength(trial, font=font) > inner:
                lines.append(w)
            else:
                lines[-1] = trial
        if len(lines) <= 3 or size <= 40:
            break
        size -= 4
    lines = lines[:3]
    asc, desc = font.getmetrics()
    line_h = asc + desc - int(size * 0.12)
    widths = [dd.textlength(ln, font=font) for ln in lines]
    W = int(max(widths)) + pad_x * 2
    H = line_h * len(lines) + pad_y * 2
    shadow_pad = 18
    img = Image.new("RGBA", (W + shadow_pad * 2, H + shadow_pad * 2), (0, 0, 0, 0))
    sh = Image.new("RGBA", img.size, (0, 0, 0, 0))
    ImageDraw.Draw(sh).rounded_rectangle(
        (shadow_pad, shadow_pad + 8, shadow_pad + W, shadow_pad + H + 8), radius=30, fill=(0, 0, 0, 150)
    )
    img.alpha_composite(sh.filter(ImageFilter.GaussianBlur(10)))
    draw = ImageDraw.Draw(img)
    draw.rounded_rectangle(
        (shadow_pad, shadow_pad, shadow_pad + W, shadow_pad + H), radius=30, fill=(255, 232, 68, 255)
    )
    y = shadow_pad + pad_y - int(size * 0.06)
    for ln, lw in zip(lines, widths):
        draw.text((shadow_pad + (W - lw) / 2, y), ln, font=font, fill=(12, 13, 16, 255))
        y += line_h
    img.save(out_path)
    return True


def _make_watermark_png(text: str, out_path: Path) -> bool:
    """Crea una marca de agua semitransparente para proteger el clip."""
    try:
        from PIL import Image, ImageDraw, ImageFont
    except ImportError:
        return False
    font_path = _find_font()
    font = ImageFont.truetype(font_path, 40) if font_path else ImageFont.load_default()
    dummy = Image.new("RGBA", (10, 10), (0, 0, 0, 0))
    dd = ImageDraw.Draw(dummy)
    bbox = dd.textbbox((0, 0), text, font=font)
    tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
    pad = 12
    img = Image.new("RGBA", (tw + pad * 2, th + pad * 2), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)
    # Sombra sutil + texto blanco semitransparente
    draw.text((pad + 2, pad - bbox[1] + 2), text, font=font, fill=(0, 0, 0, 110))
    draw.text((pad, pad - bbox[1]), text, font=font, fill=(255, 255, 255, 135))
    img.save(out_path)
    return True


_SRT_TIME_RE = re.compile(r"(\d\d):(\d\d):(\d\d)[,.](\d{3})\s*-->\s*(\d\d):(\d\d):(\d\d)[,.](\d{3})")


def _parse_srt(srt_path: Path) -> list[tuple[float, float, str]]:
    if not srt_path.exists():
        return []
    blocks = re.split(r"\r?\n\r?\n", srt_path.read_text(encoding="utf-8", errors="replace").strip())
    items: list[tuple[float, float, str]] = []
    for block in blocks:
        lines = [l.strip() for l in block.splitlines() if l.strip()]
        if len(lines) < 2:
            continue
        t_idx = 0 if _SRT_TIME_RE.search(lines[0]) else (1 if _SRT_TIME_RE.search(lines[1]) else -1)
        if t_idx < 0:
            continue
        m = _SRT_TIME_RE.search(lines[t_idx])
        if not m:
            continue
        g = [int(x) for x in m.groups()]
        start = g[0] * 3600 + g[1] * 60 + g[2] + g[3] / 1000.0
        end = g[4] * 3600 + g[5] * 60 + g[6] + g[7] / 1000.0
        text = " ".join(lines[t_idx + 1 :]).strip()
        if text and end > start:
            items.append((start, end, text))
    return items


SUB_FONT_FILES = [
    ROOT / "marca" / "fuentes" / "Poppins-ExtraBold.ttf",
    ROOT / "marca" / "fuentes" / "Poppins-Black.ttf",
]
SUB_ACCENT = (255, 232, 68, 255)  # amarillo de la marca


def _subtitle_font(size: int):
    from PIL import ImageFont

    for fp in SUB_FONT_FILES:
        if fp.exists():
            return ImageFont.truetype(str(fp), size)
    fallback = _find_font()
    return ImageFont.truetype(fallback, size) if fallback else ImageFont.load_default()


def _split_subtitles(
    items: list[tuple[float, float, str]], max_words: int = 4, max_chars: int = 24
) -> list[tuple[float, float, str]]:
    """Parte cada línea del .srt en frases cortas (estilo Reels) repartiendo el tiempo por letras."""
    out: list[tuple[float, float, str]] = []
    for start, end, text in items:
        words = text.split()
        if not words:
            continue
        chunks: list[list[str]] = [[]]
        for w in words:
            cur = chunks[-1]
            if cur and (len(cur) >= max_words or len(" ".join(cur + [w])) > max_chars):
                chunks.append([w])
            else:
                cur.append(w)
        total = sum(len(" ".join(c)) for c in chunks) or 1
        t = start
        for c in chunks:
            seg = " ".join(c)
            dur = (end - start) * len(seg) / total
            out.append((t, t + dur, seg))
            t += dur
    return out


def _make_subtitle_png(text: str, out_path: Path, max_width: int = 960) -> bool:
    """Subtítulo estilo Reels: Poppins gruesa, blanco con borde negro y la palabra clave en amarillo."""
    try:
        from PIL import Image, ImageDraw, ImageFilter
    except ImportError:
        return False
    size = 76
    font = _subtitle_font(size)
    words = text.split()
    if not words:
        return False
    # La palabra más larga (sin signos) se resalta en amarillo
    def _core(w: str) -> str:
        return re.sub(r"[^\wáéíóúüñÁÉÍÓÚÜÑ]", "", w)
    accent = max(range(len(words)), key=lambda i: len(_core(words[i])))
    if len(_core(words[accent])) < 4:
        accent = -1

    dummy = ImageDraw.Draw(Image.new("RGBA", (10, 10)))
    space = dummy.textlength(" ", font=font)
    # Ajusta tamaño si la frase no cabe en dos líneas
    while True:
        lines: list[list[int]] = [[]]
        for i, w in enumerate(words):
            trial = " ".join(words[j] for j in lines[-1] + [i])
            if lines[-1] and dummy.textlength(trial, font=font) > max_width:
                lines.append([i])
            else:
                lines[-1].append(i)
        if len(lines) <= 2 or size <= 52:
            break
        size -= 6
        font = _subtitle_font(size)
        space = dummy.textlength(" ", font=font)
    lines = lines[:2]

    stroke = max(6, size // 9)
    asc, desc = font.getmetrics()
    line_h = asc + desc
    gap = int(size * 0.08)
    pad = stroke * 3
    widths = [sum(dummy.textlength(words[i], font=font) for i in ln) + space * (len(ln) - 1) for ln in lines]
    W = int(max(widths)) + pad * 2
    H = line_h * len(lines) + gap * (len(lines) - 1) + pad * 2

    def _draw(layer, fill_main, fill_accent, with_stroke):
        d = ImageDraw.Draw(layer)
        y = pad
        for ln, lw in zip(lines, widths):
            x = pad + (W - pad * 2 - lw) / 2
            for i in ln:
                color = fill_accent if i == accent else fill_main
                kw = {"stroke_width": stroke, "stroke_fill": (0, 0, 0, 255)} if with_stroke else {}
                d.text((x, y), words[i], font=font, fill=color, **kw)
                x += d.textlength(words[i], font=font) + space
            y += line_h + gap

    # Sombra suave para que se lea sobre cualquier fondo
    shadow = Image.new("RGBA", (W, H + 8), (0, 0, 0, 0))
    _draw(shadow, (0, 0, 0, 170), (0, 0, 0, 170), True)
    shadow = shadow.filter(ImageFilter.GaussianBlur(stroke))
    img = Image.new("RGBA", (W, H + 8), (0, 0, 0, 0))
    img.alpha_composite(shadow, (0, 6))
    text_layer = Image.new("RGBA", (W, H + 8), (0, 0, 0, 0))
    _draw(text_layer, (255, 255, 255, 255), SUB_ACCENT, True)
    img.alpha_composite(text_layer)
    img.save(out_path)
    return True


def _mix_intro_voiceover(video_path: Path, voice_mp3: Path, logger: RunLogger | None = None) -> bool:
    """Mezcla la voz en off al inicio del clip bajando temporalmente el audio del directo."""
    ffmpeg = find_bin("ffmpeg")
    if not ffmpeg or not voice_mp3.exists():
        return False
    vdur = probe_duration(voice_mp3)
    if vdur <= 0.3:
        return False
    duck_end = vdur + 0.35
    out_tmp = video_path.with_name(video_path.stem + "_voztmp.mp4")
    fc = (
        f"[0:a]volume=enable='between(t,0,{duck_end:.2f})':volume=0.22[orig];"
        f"[1:a]volume=1.35[voz];"
        f"[orig][voz]amix=inputs=2:duration=first:dropout_transition=0,loudnorm=I=-14:TP=-1.5:LRA=11[aout]"
    )
    cmd = [
        ffmpeg, "-y",
        "-i", str(video_path),
        "-i", str(voice_mp3),
        "-filter_complex", fc,
        "-map", "0:v",
        "-map", "[aout]",
        "-c:v", "copy",
        "-c:a", "aac", "-b:a", "128k",
        "-movflags", "+faststart",
        str(out_tmp),
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=180)
    if proc.returncode != 0 or not out_tmp.exists():
        if logger:
            logger.log("editor", f"No se pudo mezclar voz en off: {proc.stderr[-220:]}")
        out_tmp.unlink(missing_ok=True)
        return False
    out_tmp.replace(video_path)
    return True


def _make_outro_card_png(base_frame_path: Path, out_path: Path, channel_name: str = "Hoy También") -> bool:
    """Genera la tarjeta CTA de cierre (1080x1920, sin emojis para evitar cuadros vacíos)."""
    try:
        from PIL import Image, ImageDraw, ImageFilter, ImageFont
    except ImportError:
        return False

    W, H = 1080, 1920
    if base_frame_path.exists():
        bg = Image.open(base_frame_path).convert("RGB").resize((W, H), Image.LANCZOS)
        bg = bg.filter(ImageFilter.GaussianBlur(10))
    else:
        bg = Image.new("RGB", (W, H), (10, 12, 16))

    dim = Image.new("RGBA", (W, H), (6, 8, 12, 162))
    canvas = Image.alpha_composite(bg.convert("RGBA"), dim)
    draw = ImageDraw.Draw(canvas)

    card_w, card_h = 880, 720
    cx0, cy0 = (W - card_w) // 2, (H - card_h) // 2
    cx1, cy1 = cx0 + card_w, cy0 + card_h
    draw.rounded_rectangle(
        (cx0, cy0, cx1, cy1),
        radius=36,
        fill=(13, 17, 26, 232),
        outline=(255, 232, 68, 240),
        width=5,
    )

    def _font(sz: int):
        fp = _find_font()
        return ImageFont.truetype(fp, sz) if fp else ImageFont.load_default()

    def _center_text(y: int, txt: str, font, fill) -> int:
        bbox = draw.textbbox((0, 0), txt, font=font)
        tw, th = bbox[2] - bbox[0], bbox[3] - bbox[1]
        draw.text(((W - tw) // 2, y - bbox[1]), txt, font=font, fill=fill)
        return y + th

    logo_path = ROOT / "marca" / "logo_hoy_tambien.png"
    y_cursor = cy0 + 52
    if logo_path.exists():
        try:
            ls = 136
            logo = Image.open(logo_path).convert("RGBA").resize((ls, ls), Image.LANCZOS)
            mask = Image.new("L", (ls, ls), 0)
            ImageDraw.Draw(mask).ellipse((0, 0, ls - 1, ls - 1), fill=255)
            ring = Image.new("RGBA", (ls + 10, ls + 10), (0, 0, 0, 0))
            ImageDraw.Draw(ring).ellipse((0, 0, ls + 9, ls + 9), fill=(255, 232, 68, 220))
            canvas.alpha_composite(ring, ((W - (ls + 10)) // 2, y_cursor - 5))
            canvas.paste(logo, ((W - ls) // 2, y_cursor), mask)
            draw = ImageDraw.Draw(canvas)
            y_cursor += ls + 42
        except Exception:
            y_cursor += 20
    else:
        y_cursor += 40

    y_cursor = _center_text(y_cursor, "¡SI TE GUSTÓ EL CLIP!", _font(52), (255, 232, 68, 255)) + 30
    y_cursor = _center_text(y_cursor, "DALE ME GUSTA", _font(48), (255, 255, 255, 255)) + 14
    y_cursor = _center_text(y_cursor, "Y SÍGUENOS", _font(48), (255, 255, 255, 255)) + 44

    f_pill = _font(30)
    t_left = "ME GUSTA"
    t_right = f"+ SEGUIR · {channel_name.upper()}"
    bl = draw.textbbox((0, 0), t_left, font=f_pill)
    br = draw.textbbox((0, 0), t_right, font=f_pill)
    pw_l = (bl[2] - bl[0]) + 56
    pw_r = (br[2] - br[0]) + 56
    ph = 76
    gap = 24
    total_w = pw_l + gap + pw_r
    px0 = (W - total_w) // 2

    draw.rounded_rectangle((px0, y_cursor, px0 + pw_l, y_cursor + ph), radius=38, fill=(255, 232, 68, 255))
    draw.text(
        (px0 + (pw_l - (bl[2] - bl[0])) // 2, y_cursor + (ph - (bl[3] - bl[1])) // 2 - bl[1]),
        t_left,
        font=f_pill,
        fill=(10, 12, 16, 255),
    )

    rx0 = px0 + pw_l + gap
    draw.rounded_rectangle((rx0, y_cursor, rx0 + pw_r, y_cursor + ph), radius=38, fill=(59, 130, 246, 255))
    draw.text(
        (rx0 + (pw_r - (br[2] - br[0])) // 2, y_cursor + (ph - (br[3] - br[1])) // 2 - br[1]),
        t_right,
        font=f_pill,
        fill=(255, 255, 255, 255),
    )

    y_cursor += ph + 44
    _center_text(y_cursor, "CLIPS NUEVOS TODOS LOS DÍAS", _font(26), (168, 180, 198, 255))

    canvas.convert("RGB").save(out_path, format="PNG")
    return True


def _get_or_create_outro_audio(text: str, settings: Settings, logger: RunLogger | None = None) -> Path | None:
    """Genera y guarda en caché el audio de cierre para reutilizarlo sin gastar créditos por clip."""
    if not settings.enable_voiceover or not (text or "").strip():
        return None
    provider = (os.environ.get("VOICE_PROVIDER") or "elevenlabs").strip().lower()
    digest = hashlib.sha1(text.strip().encode("utf-8")).hexdigest()[:8]
    LOGS_DIR.mkdir(parents=True, exist_ok=True)
    cached = LOGS_DIR / f"outro_cta_{provider}_{digest}.mp3"
    if cached.exists() and cached.stat().st_size > 1024:
        return cached
    if synthesize_voiceover(text, cached, voice=settings.voice_name, logger=logger):
        return cached
    cached.unlink(missing_ok=True)
    return None


def append_outro_cta(video_path: Path, settings: Settings, logger: RunLogger | None = None) -> bool:
    """Agrega una pantalla final Hoy También con voz al final del clip (>= 5 s)."""
    ffmpeg = find_bin("ffmpeg")
    if not ffmpeg or not video_path.exists():
        return False
    total_dur = probe_duration(video_path)
    if total_dur < 5.0:
        return False

    frame_ts = max(0.1, total_dur - 0.3)
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        frame_jpg = tmp / "last_frame.jpg"
        outro_card = tmp / "outro_card.png"
        outro_seg = tmp / "outro_seg.mp4"
        out_tmp = video_path.with_name(video_path.stem + "_outrotmp.mp4")

        subprocess.run(
            [ffmpeg, "-y", "-ss", f"{frame_ts:.2f}", "-i", str(video_path), "-frames:v", "1", "-q:v", "2", str(frame_jpg)],
            capture_output=True,
            timeout=60,
        )
        if not _make_outro_card_png(frame_jpg, outro_card, settings.channel_name):
            return False

        outro_mp3 = _get_or_create_outro_audio(settings.outro_cta_text, settings, logger=logger)
        if outro_mp3:
            outro_dur = max(2.4, probe_duration(outro_mp3) + 0.35)
            seg_cmd = [
                ffmpeg, "-y",
                "-loop", "1", "-t", f"{outro_dur:.2f}", "-i", str(outro_card),
                "-i", str(outro_mp3),
                "-vf", "fps=30,scale=1080:1920,setsar=1,format=yuv420p",
                "-af", f"apad,atrim=0:{outro_dur:.2f},aresample=44100,aformat=channel_layouts=stereo,loudnorm=I=-14:TP=-1.5:LRA=11",
                "-c:v", "libx264", "-preset", "veryfast", "-crf", "22", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-b:a", "128k",
                "-shortest",
                str(outro_seg),
            ]
        else:
            outro_dur = 2.6
            seg_cmd = [
                ffmpeg, "-y",
                "-loop", "1", "-t", f"{outro_dur:.2f}", "-i", str(outro_card),
                "-f", "lavfi", "-t", f"{outro_dur:.2f}", "-i", "anullsrc=r=44100:cl=stereo",
                "-vf", "fps=30,scale=1080:1920,setsar=1,format=yuv420p",
                "-c:v", "libx264", "-preset", "veryfast", "-crf", "22", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-b:a", "128k",
                "-shortest",
                str(outro_seg),
            ]

        p_seg = subprocess.run(seg_cmd, capture_output=True, text=True, timeout=120)
        if p_seg.returncode != 0 or not outro_seg.exists():
            if logger:
                logger.log("editor", f"No se pudo crear cierre CTA: {p_seg.stderr[-220:]}")
            return False

        fc = (
            "[0:v]fps=30,scale=1080:1920,setsar=1,setpts=PTS-STARTPTS[v1];"
            "[1:v]fps=30,scale=1080:1920,setsar=1,setpts=PTS-STARTPTS[v2];"
            "[0:a]aresample=44100,aformat=channel_layouts=stereo,asetpts=PTS-STARTPTS[a1];"
            "[1:a]aresample=44100,aformat=channel_layouts=stereo,asetpts=PTS-STARTPTS[a2];"
            "[v1][a1][v2][a2]concat=n=2:v=1:a=1[vout][aout]"
        )
        concat_cmd = [
            ffmpeg, "-y",
            "-i", str(video_path),
            "-i", str(outro_seg),
            "-filter_complex", fc,
            "-map", "[vout]",
            "-map", "[aout]",
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "22", "-pix_fmt", "yuv420p",
            "-c:a", "aac", "-b:a", "128k",
            "-movflags", "+faststart",
            str(out_tmp),
        ]
        p_cat = subprocess.run(concat_cmd, capture_output=True, text=True, timeout=300)
        if p_cat.returncode != 0 or not out_tmp.exists():
            if logger:
                logger.log("editor", f"No se pudo agregar cierre CTA: {p_cat.stderr[-220:]}")
            out_tmp.unlink(missing_ok=True)
            return False
        out_tmp.replace(video_path)

    if logger:
        logger.log("editor", f"Pausa final CTA agregada en {video_path.name} (+{outro_dur:.1f} s)")
    return True


def burn_subtitles_pillow(
    video_path: Path, srt_path: Path, logger: RunLogger | None = None, y_expr: str = "H-h-300"
) -> bool:
    """Quema subtítulos .srt sobre un MP4 usando PNGs de Pillow (no requiere libass/drawtext)."""
    ffmpeg = find_bin("ffmpeg")
    if not ffmpeg:
        return False
    subs = _parse_srt(srt_path)
    if not subs:
        return False
    # Frases cortas estilo Reels; tope de 90 para mantener el comando ffmpeg rápido
    subs = _split_subtitles(subs)[:90]

    with tempfile.TemporaryDirectory() as td:
        tmp_dir = Path(td)
        extra_inputs: list[str] = []
        chains: list[str] = []
        cur = "[0:v]"
        idx = 1
        for start, end, text in subs:
            png = tmp_dir / f"sub_{idx:02d}.png"
            if not _make_subtitle_png(text, png):
                return False
            extra_inputs.extend(["-i", str(png)])
            nxt = f"[sv{idx}]"
            chains.append(
                f"{cur}[{idx}:v]overlay=(W-w)/2:{y_expr}:enable='between(t,{start:.2f},{end:.2f})'{nxt}"
            )
            cur = nxt
            idx += 1

        if not chains:
            return False

        out_tmp = video_path.with_name(video_path.stem + "_subtmp.mp4")
        fc = ";".join(chains)
        cmd = [
            ffmpeg, "-y",
            "-i", str(video_path),
            *extra_inputs,
            "-filter_complex", fc,
            "-map", cur,
            "-map", "0:a?",
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "22", "-pix_fmt", "yuv420p",
            "-c:a", "copy",
            "-movflags", "+faststart",
            str(out_tmp),
        ]
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=300)
        if proc.returncode != 0 or not out_tmp.exists():
            if logger:
                logger.log("editor", f"No se pudieron quemar subtítulos Pillow: {proc.stderr[-220:]}")
            out_tmp.unlink(missing_ok=True)
            return False
        out_tmp.replace(video_path)
    return True


_COVER_STOPWORDS = {
    "de", "del", "la", "las", "el", "los", "en", "y", "a", "un", "una", "unos", "unas",
    "que", "con", "por", "para", "al", "se", "su", "sus", "lo", "le", "les", "es", "fue",
    "sobre", "como", "más", "mas", "muy", "esto", "esta", "este", "eso", "esa", "ese",
}


def _short_cover_headline(title: str) -> str:
    """Extrae 2 a 4 palabras de impacto del título para la miniatura."""
    words = [re.sub(r"^[^\wáéíóúüñÁÉÍÓÚÜÑ]+|[^\wáéíóúüñÁÉÍÓÚÜÑ!?]+$", "", w) for w in (title or "").split()]
    words = [w for w in words if w]
    if len(words) <= 4:
        return " ".join(words).upper()
    important = [w for w in words if w.lower().strip("!?") not in _COVER_STOPWORDS]
    chosen = important[:3] if len(important) >= 2 else words[:3]
    return " ".join(chosen).upper()


def generate_expressive_cover(
    video_path: Path,
    title: str,
    cover_path: Path,
    logger: RunLogger | None = None,
) -> bool:
    """Elige el frame más nítido/expresivo (entre 10% y 72%) y agrega titular corto en Poppins Black."""
    ffmpeg = find_bin("ffmpeg")
    if not ffmpeg or not video_path.exists():
        return False

    duration = probe_duration(video_path) or 10.0
    cover_path.parent.mkdir(parents=True, exist_ok=True)
    # Puntos entre 10% y 72% para evitar pantallas de cierre CTA
    ratios = [0.12, 0.24, 0.36, 0.48, 0.60, 0.70]
    timestamps = sorted({round(max(0.2, min(duration - 0.5, duration * r)), 2) for r in ratios})
    if not timestamps:
        timestamps = [0.5]

    try:
        from PIL import Image, ImageDraw, ImageEnhance, ImageFilter, ImageFont, ImageStat
    except ImportError:
        ts = timestamps[0]
        subprocess.run(
            [ffmpeg, "-y", "-ss", f"{ts:.2f}", "-i", str(video_path), "-frames:v", "1", "-q:v", "2", str(cover_path)],
            capture_output=True,
            timeout=60,
        )
        return cover_path.exists()

    best_score = -1e9
    best_path: Path | None = None
    with tempfile.TemporaryDirectory() as td:
        tdir = Path(td)
        for i, ts in enumerate(timestamps):
            cand = tdir / f"f_{i}.jpg"
            subprocess.run(
                [ffmpeg, "-y", "-ss", f"{ts:.2f}", "-i", str(video_path), "-frames:v", "1", "-q:v", "3", str(cand)],
                capture_output=True,
                timeout=30,
            )
            if not cand.exists() or cand.stat().st_size < 1000:
                continue
            try:
                with Image.open(cand) as im:
                    small = im.convert("RGB").resize((216, 384))
                    # Evalúa nitidez sobre el área central de caras/acción
                    crop = small.crop((16, 40, 200, 320))
                    edges = crop.convert("L").filter(ImageFilter.FIND_EDGES)
                    sharp = ImageStat.Stat(edges).stddev[0]
                    gray = ImageStat.Stat(crop.convert("L"))
                    bright = gray.mean[0]
                    contrast = gray.stddev[0]
                    hsv = crop.convert("HSV")
                    sat = ImageStat.Stat(hsv).mean[1]
                    # Penaliza frames muy oscuros o quemados
                    b_pen = max(0.0, 62.0 - bright) * 0.9 + max(0.0, bright - 205.0) * 1.1
                    score = sharp * 1.5 + contrast * 0.75 + sat * 0.25 - b_pen
                    if score > best_score:
                        best_score = score
                        best_path = cand
            except Exception:
                continue

        if not best_path:
            subprocess.run(
                [ffmpeg, "-y", "-ss", f"{timestamps[0]:.2f}", "-i", str(video_path), "-frames:v", "1", "-q:v", "2", str(cover_path)],
                capture_output=True,
                timeout=60,
            )
            return cover_path.exists()

        try:
            img = Image.open(best_path).convert("RGB")
            img = ImageEnhance.Contrast(img).enhance(1.12)
            img = ImageEnhance.Color(img).enhance(1.10)
            img = ImageEnhance.Sharpness(img).enhance(1.15)
            W, H = img.size
            rgba = img.convert("RGBA")

            # Degradado oscuro suave en el tercio inferior para que el texto destaque sin tapar el centro
            grad = Image.new("RGBA", (W, H), (0, 0, 0, 0))
            gd = ImageDraw.Draw(grad)
            y_start = int(H * 0.62)
            for y in range(y_start, H):
                alpha = int(185 * ((y - y_start) / max(1, H - y_start)))
                gd.line([(0, y), (W, y)], fill=(6, 8, 12, alpha))
            rgba = Image.alpha_composite(rgba, grad)

            headline = _short_cover_headline(title)
            if headline:
                black_fp = ROOT / "marca" / "fuentes" / "Poppins-Black.ttf"
                fp = str(black_fp) if black_fp.exists() else _find_font()
                draw = ImageDraw.Draw(rgba)
                size = max(56, int(W * 0.105))
                max_w = int(W * 0.88)
                words = headline.split()
                while True:
                    font = ImageFont.truetype(fp, size) if fp else ImageFont.load_default()
                    lines: list[str] = [""]
                    for w in words:
                        trial = (lines[-1] + " " + w).strip()
                        if lines[-1] and draw.textlength(trial, font=font) > max_w:
                            lines.append(w)
                        else:
                            lines[-1] = trial
                    if len(lines) <= 2 or size <= 44:
                        break
                    size -= 6
                lines = lines[:2]
                stroke = max(6, size // 10)
                asc, desc = font.getmetrics()
                line_h = asc + desc - int(size * 0.1)
                total_h = line_h * len(lines)
                y = H - total_h - int(H * 0.085)
                for ln in lines:
                    lw = draw.textlength(ln, font=font)
                    draw.text(
                        ((W - lw) / 2, y),
                        ln,
                        font=font,
                        fill=(255, 232, 68, 255),
                        stroke_width=stroke,
                        stroke_fill=(0, 0, 0, 255),
                    )
                    y += line_h

            rgba.convert("RGB").save(cover_path, format="JPEG", quality=92)
            return True
        except Exception as exc:
            if logger:
                logger.log("editor", f"Miniatura expresiva fallback simple: {exc}")
            subprocess.run(
                [ffmpeg, "-y", "-ss", f"{timestamps[0]:.2f}", "-i", str(video_path), "-frames:v", "1", "-q:v", "2", str(cover_path)],
                capture_output=True,
                timeout=60,
            )
            return cover_path.exists()


def render_vertical_clip(
    source_video: Path,
    clip: ClipCandidate,
    out_dir: Path,
    meta: dict,
    settings: Settings,
    logger: RunLogger,
) -> dict:
    """Genera clip MP4 1080x1920, portada JPG y archivo metadata JSON."""
    ffmpeg = find_bin("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("No se encontró ffmpeg instalado en el sistema.")

    out_dir.mkdir(parents=True, exist_ok=True)
    stem = f"clip_{clip.index:02d}"
    raw_cut = out_dir / f"{stem}_raw.mp4"
    final_mp4 = out_dir / f"{stem}.mp4"
    cover_jpg = out_dir / f"{stem}_portada.jpg"
    badge_png = out_dir / f"{stem}_badge.png"
    wm_png = out_dir / f"{stem}_wm.png"
    cap_png = out_dir / f"{stem}_cap.png"
    srt_path = out_dir / f"{stem}.srt"
    json_path = out_dir / f"{stem}.json"

    # 1) Corte rápido de precisión
    cut_cmd = [
        ffmpeg, "-y",
        "-ss", f"{clip.start:.2f}",
        "-i", str(source_video),
        "-t", f"{clip.duration:.2f}",
        "-c:v", "libx264", "-preset", "veryfast", "-crf", "22",
        "-c:a", "aac", "-b:a", "128k",
        str(raw_cut),
    ]
    p_cut = subprocess.run(cut_cmd, capture_output=True, text=True, timeout=240)
    if p_cut.returncode != 0:
        raise RuntimeError(f"Error cortando clip {clip.index}: {p_cut.stderr[-300:]}")

    # 2) Subtítulos opcionales
    has_srt = transcribe_clip_srt(raw_cut, srt_path, settings, logger)

    # 2b) Efectos del clip: zoom en momentos, círculos/flechas y diseño para streamers
    fx = normalize_effects(meta.get("effects"), clip.duration)
    # Zoom automático en los picos de emoción cuando el clip no trae efectos marcados a mano
    if not meta.get("effects") and os.environ.get("AUTO_ZOOM", "1").strip().lower() not in {"0", "false", "no"}:
        try:
            from .effects import auto_zoom_effects

            from .effects import detect_streamer_cam, load_streamer_cam, save_streamer_cam

            sid = str(meta.get("streamer_id") or "")
            # En campañas (podcasts, entrevistas) no hay webcam: el zoom va solo a caras reales
            from .config import load_streamers

            podcast = bool(meta.get("campaign")) or any(
                s.get("id") == sid and s.get("sin_webcam") for s in load_streamers()
            )
            cam = None if podcast else load_streamer_cam(sid)
            if not cam and not podcast:
                cam = detect_streamer_cam(raw_cut, clip.duration)
                if cam:
                    save_streamer_cam(sid, cam, source="auto")
                    logger.log("editor", f"Cámara del streamer detectada en {cam}")
            fx["zooms"] = auto_zoom_effects(raw_cut, clip.duration, logger=logger, cam=cam, faces_only=podcast)
            if cam and not fx.get("cam"):
                fx["cam"] = cam
        except Exception as exc:
            logger.log("editor", f"Zoom automático omitido: {exc}")
    fx_cut = out_dir / f"{stem}_fx.mp4"
    main_src = raw_cut
    if fx.get("zooms") or fx.get("marks"):
        if apply_zoom_and_marks(raw_cut, fx_cut, fx, logger):
            main_src = fx_cut
    use_layout = fx.get("layout", "normal") != "normal"

    # 3) Composición vertical 1080x1920
    brand_text = f"{settings.watermark_text}  |  {meta.get('handle', '@streamer')}"
    has_drawtext = _ffmpeg_has_filter(ffmpeg, "drawtext")
    # Siempre usamos los subtítulos propios (Poppins + borde + palabra clave) para un estilo uniforme
    has_subtitles = False
    # En clips de campañas (Content Rewards) el clip es de la marca: sin marca de Hoy También
    is_campaign = bool(meta.get("campaign"))
    has_badge_png = False if (has_drawtext or is_campaign) else _make_badge_png(brand_text, badge_png)
    has_wm_png = False if is_campaign else _make_watermark_png(settings.watermark_text, wm_png)
    # Logo de la marca (obligatorio en muchas campañas): reemplaza a la marca de agua
    camp_logo = Path(str((meta.get("campaign") or {}).get("logo") or ""))
    if is_campaign and camp_logo.is_file():
        try:
            from PIL import Image

            with Image.open(camp_logo) as lg:
                lg = lg.convert("RGBA")
                lg.thumbnail((360, 200), Image.LANCZOS)
                alfa = lg.getchannel("A")
                tope = alfa.getextrema()[1] or 255
                lg.putalpha(alfa.point(lambda v: min(255, round(v * 255 / tope))))  # logo a opacidad completa
                # Placa oscura detrás para que el logo se lea sobre cualquier fondo
                from PIL import ImageDraw

                px, py = 26, 18
                size = (lg.width + px * 2, lg.height + py * 2)
                big = Image.new("RGBA", (size[0] * 3, size[1] * 3), (0, 0, 0, 0))
                ImageDraw.Draw(big).rounded_rectangle((0, 0, big.width - 1, big.height - 1), radius=66, fill=(12, 12, 14, 205))
                plate = big.resize(size, Image.LANCZOS)
                plate.alpha_composite(lg, (px, py))
                plate.save(wm_png)
            has_wm_png = True
        except Exception as exc:
            logger.log("editor", f"No se pudo preparar el logo de la campaña: {exc}")
    has_cap_png = _make_hook_caption_png(clip.title, cap_png)

    extra_inputs: list[str] = []
    input_idx = 1
    badge_idx: int | None = None
    wm_idx: int | None = None
    cap_idx: int | None = None
    if has_badge_png:
        extra_inputs.extend(["-i", str(badge_png)])
        badge_idx = input_idx
        input_idx += 1
    if has_wm_png:
        extra_inputs.extend(["-i", str(wm_png)])
        wm_idx = input_idx
        input_idx += 1
    if has_cap_png:
        extra_inputs.extend(["-i", str(cap_png)])
        cap_idx = input_idx
        input_idx += 1

    overlay_parts: list[str] = []
    if has_drawtext and not is_campaign:
        font = _find_font()
        if font:
            brand = _escape_drawtext(brand_text)
            overlay_parts.append(
                f"drawtext=fontfile='{font}':text='{brand}':"
                "x=(w-text_w)/2:y=110:fontsize=34:fontcolor=white:"
                "box=1:boxcolor=black@0.48:boxborderw=18"
            )

    if has_subtitles:
        escaped_srt = str(srt_path).replace("\\", "/").replace(":", "\\:")
        overlay_parts.append(
            f"subtitles='{escaped_srt}':force_style='FontSize=18,Bold=1,PrimaryColour=&H00FFFFFF,OutlineColour=&H00000000,Outline=2,MarginV=120'"
        )

    tail = ("," + ",".join(overlay_parts)) if overlay_parts else ""
    sub_y = "H-h-300"
    if use_layout:
        cam_idx = input_idx
        extra_inputs.extend(["-i", str(raw_cut)])
        input_idx += 1
        fc, pos = layout_filter(fx, probe_dims(raw_cut), "[0:v]", f"[{cam_idx}:v]")
        sub_y = pos.get("sub_y", sub_y)
        cur = "[v0]"
        if tail:
            fc += f";{cur}{tail[1:]}[v0t]"
            cur = "[v0t]"
        n = 0
        for idx_, key in ((badge_idx, "badge"), (cap_idx, "caption"), (wm_idx, "wm")):
            if idx_ is None:
                continue
            n += 1
            fc += f";{cur}[{idx_}:v]overlay={pos[key]}[lo{n}]"
            cur = f"[lo{n}]"
        fc += f";{cur}null[vout]"
        filter_args = ["-filter_complex", fc]
        map_v = ["-map", "[vout]", "-map", "0:a?"]
    elif settings.clip_layout == "crop":
        base = "scale=1080:1920:force_original_aspect_ratio=increase,crop=1080:1920"
        if badge_idx is not None or wm_idx is not None:
            fc = f"[0:v]{base}{tail}[v0]"
            cur = "[v0]"
            if badge_idx is not None:
                fc += f";{cur}[{badge_idx}:v]overlay=(W-w)/2:105[v1]"
                cur = "[v1]"
            if wm_idx is not None:
                fc += f";{cur}[{wm_idx}:v]overlay=W-w-36:(H/2)+200[vout]"
            else:
                fc = fc.rsplit(cur, 1)[0] + "[vout]"
            filter_args = ["-filter_complex", fc]
            map_v = ["-map", "[vout]", "-map", "0:a?"]
        else:
            filter_args = ["-vf", f"{base}{tail}"]
            map_v = []
    else:
        blur_base = (
            "[0:v]scale=1080:1920:force_original_aspect_ratio=increase,"
            "crop=1080:1920,boxblur=24:4,eq=brightness=-0.12[bg];"
            "[0:v]scale=1080:-2:force_original_aspect_ratio=decrease[fg];"
            f"[bg][fg]overlay=(W-w)/2:(H-h)/2{tail}[v0]"
        )
        fc = blur_base
        cur = "[v0]"
        if badge_idx is not None:
            fc += f";{cur}[{badge_idx}:v]overlay=(W-w)/2:105[v1]"
            cur = "[v1]"
        if cap_idx is not None:
            fc += f";{cur}[{cap_idx}:v]overlay=x='(W-w)/2':y='max(190,640-h)'[v2]"
            cur = "[v2]"
        if wm_idx is not None:
            fc += f";{cur}[{wm_idx}:v]overlay=W-w-36:(H/2)+200[vout]"
        else:
            fc = fc.rsplit(cur, 1)[0] + "[vout]"
        filter_args = ["-filter_complex", fc]
        map_v = ["-map", "[vout]", "-map", "0:a?"]

    render_cmd = [
        ffmpeg, "-y",
        "-i", str(main_src),
        *extra_inputs,
        *filter_args,
        *map_v,
        "-af", "loudnorm=I=-14:TP=-1.5:LRA=11",
        "-c:v", "libx264", "-preset", "veryfast", "-crf", "22", "-pix_fmt", "yuv420p",
        "-c:a", "aac", "-b:a", "128k",
        "-movflags", "+faststart",
        str(final_mp4),
    ]
    p_ren = subprocess.run(render_cmd, capture_output=True, text=True, timeout=300)
    if p_ren.returncode != 0:
        raise RuntimeError(f"Error renderizando clip {clip.index}: {p_ren.stderr[-400:]}")

    # 3b) Si ffmpeg no tiene libass (`subtitles`), quema los subtítulos .srt con Pillow
    if has_srt and not has_subtitles:
        ok_subs = burn_subtitles_pillow(final_mp4, srt_path, logger=logger, y_expr=sub_y)
        if ok_subs:
            logger.log("editor", f"Subtítulos quemados en {stem}.mp4 ({srt_path.name})")

    # 3c) Voz en off automática de intro (ElevenLabs / Edge TTS) con ducking del audio del directo
    intro_text = (getattr(clip, "intro_voice", "") or clip.title or "").strip()
    voz_mp3 = out_dir / f"{stem}_voz.mp3"
    if settings.enable_voiceover and intro_text and not is_campaign:
        if synthesize_voiceover(intro_text, voz_mp3, voice=settings.voice_name, logger=logger):
            if _mix_intro_voiceover(final_mp4, voz_mp3, logger=logger):
                logger.log("editor", f"Voz en off agregada en {stem}.mp4 ({settings.voice_name})")
        voz_mp3.unlink(missing_ok=True)

    # 3d) Pantalla final CTA pidiendo me gusta y seguir a Hoy También (audio en caché)
    if settings.enable_outro_cta and not is_campaign:
        append_outro_cta(final_mp4, settings, logger=logger)

    final_dur = probe_duration(final_mp4) or clip.duration

    # 4) Portada JPG expresiva (mejor fotograma + titular corto en Poppins Black)
    generate_expressive_cover(final_mp4, clip.title, cover_jpg, logger=logger)

    # 4b) Revisión local de riesgo de música con copyright
    copyright_info = analyze_audio_copyright_risk(final_mp4, srt_path if has_srt else None)
    if copyright_info.get("risk") in {"medio", "alto"}:
        logger.log("editor", f"Alerta audio ({copyright_info['risk']}, {copyright_info['score']}/100): {copyright_info['reason']}")

    # Limpia archivos temporales
    raw_cut.unlink(missing_ok=True)
    fx_cut.unlink(missing_ok=True)
    badge_png.unlink(missing_ok=True)
    wm_png.unlink(missing_ok=True)
    cap_png.unlink(missing_ok=True)

    hook_style = getattr(clip, "hook_style", "") or classify_hook_style(clip.title)
    debate_question = getattr(clip, "debate_question", "") or ""
    record = {
        "clip_id": f"{meta['id']}_{stem}",
        "stream_id": meta["id"],
        "streamer_id": meta.get("streamer_id", ""),
        "streamer_name": meta.get("streamer_name", ""),
        "handle": meta.get("handle", ""),
        "source_title": meta.get("title", ""),
        "source_url": meta.get("url", ""),
        "title": clip.title,
        "hook_style": hook_style,
        "debate_question": debate_question,
        "intro_voice": intro_text,
        "description": clip.description,
        "hashtags": clip.hashtags,
        "start": clip.start,
        "end": clip.end,
        "duration": round(final_dur, 2),
        "score": clip.score,
        "copyright_check": copyright_info,
        "video_path": str(final_mp4),
        "cover_path": str(cover_jpg) if cover_jpg.exists() else "",
        "srt_path": str(srt_path) if srt_path.exists() else "",
        "effects": fx if has_effects(fx) else {},
        "campaign": meta.get("campaign") or None,
        "platforms": list(settings.publish_platforms),
        "status": "pendiente_revision",
    }
    json_path.write_text(json.dumps(record, ensure_ascii=False, indent=2), encoding="utf-8")
    logger.log("editor", f"Exportado {stem}.mp4 ({clip.duration:.0f} s, puntaje {clip.score}/10)")
    return record
