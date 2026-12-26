"""Efectos de edición por clip: zoom en momentos, círculos/flechas de énfasis y diseños para streamers.

Todas las coordenadas se guardan normalizadas (0-1) sobre el cuadro ORIGINAL del directo (16:9),
y los tiempos son segundos relativos al inicio del clip.

Formato guardado en cada clip de la cola (clave "effects"):
{
  "layout": "normal" | "split" | "cam_big",
  "focus_x": 0.5,                                                  # encuadre horizontal de la parte de arriba (split)
  "cam": {"x": 0.70, "y": 0.0, "w": 0.30, "h": 0.30},          # zona de la cámara del streamer
  "zooms": [{"t": 4.0, "dur": 2.5, "x": 0.5, "y": 0.5, "scale": 1.6}],
  "marks": [{"t": 6.0, "dur": 2.0, "type": "circle"|"arrow", "x": 0.4, "y": 0.6, "size": 0.22, "color": "#FFE844"}]
}
"""
from __future__ import annotations

import math
import subprocess
from pathlib import Path

from .config import RunLogger, find_bin

LAYOUTS = {"normal", "split", "cam_big"}
MARK_TYPES = {"circle", "arrow"}
DEFAULT_COLOR = "#FFE844"

# Plantillas rápidas de la cámara del streamer (esquinas típicas de OBS)
CAM_PRESETS = {
    "arriba_izq": {"x": 0.0, "y": 0.0, "w": 0.30, "h": 0.32},
    "arriba_der": {"x": 0.70, "y": 0.0, "w": 0.30, "h": 0.32},
    "abajo_izq": {"x": 0.0, "y": 0.68, "w": 0.30, "h": 0.32},
    "abajo_der": {"x": 0.70, "y": 0.68, "w": 0.30, "h": 0.32},
}


def _clamp(v, lo: float, hi: float, default: float) -> float:
    try:
        f = float(v)
    except (TypeError, ValueError):
        return default
    if math.isnan(f):
        return default
    return max(lo, min(hi, f))


def _hex_to_rgba(color: str, alpha: int = 255) -> tuple[int, int, int, int]:
    c = (color or DEFAULT_COLOR).lstrip("#")
    if len(c) != 6:
        c = DEFAULT_COLOR.lstrip("#")
    try:
        return (int(c[0:2], 16), int(c[2:4], 16), int(c[4:6], 16), alpha)
    except ValueError:
        return (255, 232, 68, alpha)


def normalize_effects(raw: dict | None, clip_duration: float = 600.0) -> dict:
    """Limpia y valida los efectos que llegan del panel."""
    raw = raw or {}
    dur = max(1.0, float(clip_duration or 600.0))
    layout = str(raw.get("layout") or "normal").strip().lower()
    if layout not in LAYOUTS:
        layout = "normal"

    cam = None
    rc = raw.get("cam")
    if isinstance(rc, dict):
        w = _clamp(rc.get("w"), 0.05, 1.0, 0.3)
        h = _clamp(rc.get("h"), 0.05, 1.0, 0.3)
        x = _clamp(rc.get("x"), 0.0, 1.0 - w, 0.7)
        y = _clamp(rc.get("y"), 0.0, 1.0 - h, 0.0)
        cam = {"x": round(x, 4), "y": round(y, 4), "w": round(w, 4), "h": round(h, 4)}
    if layout != "normal" and cam is None:
        cam = dict(CAM_PRESETS["arriba_der"])

    zooms = []
    for z in raw.get("zooms") or []:
        if not isinstance(z, dict):
            continue
        t = _clamp(z.get("t"), 0.0, dur, 0.0)
        zd = _clamp(z.get("dur"), 0.5, 30.0, 2.5)
        zooms.append({
            "t": round(t, 2),
            "dur": round(min(zd, max(0.5, dur - t)), 2),
            "x": round(_clamp(z.get("x"), 0.0, 1.0, 0.5), 4),
            "y": round(_clamp(z.get("y"), 0.0, 1.0, 0.5), 4),
            "scale": round(_clamp(z.get("scale"), 1.1, 3.0, 1.6), 2),
        })
    zooms.sort(key=lambda z: z["t"])
    # Evita zooms superpuestos (el siguiente empieza cuando termina el anterior)
    cleaned: list[dict] = []
    for z in zooms:
        if cleaned and z["t"] < cleaned[-1]["t"] + cleaned[-1]["dur"]:
            prev = cleaned[-1]
            prev["dur"] = round(max(0.5, z["t"] - prev["t"]), 2)
        cleaned.append(z)

    marks = []
    for m in raw.get("marks") or []:
        if not isinstance(m, dict):
            continue
        mtype = str(m.get("type") or "circle").lower()
        if mtype not in MARK_TYPES:
            continue
        t = _clamp(m.get("t"), 0.0, dur, 0.0)
        md = _clamp(m.get("dur"), 0.4, 30.0, 2.0)
        color = str(m.get("color") or DEFAULT_COLOR)
        if not color.startswith("#") or len(color) != 7:
            color = DEFAULT_COLOR
        marks.append({
            "t": round(t, 2),
            "dur": round(min(md, max(0.4, dur - t)), 2),
            "type": mtype,
            "x": round(_clamp(m.get("x"), 0.0, 1.0, 0.5), 4),
            "y": round(_clamp(m.get("y"), 0.0, 1.0, 0.5), 4),
            "size": round(_clamp(m.get("size"), 0.06, 0.6, 0.22), 3),
            "color": color,
        })
    marks.sort(key=lambda m: m["t"])
    focus_x = round(_clamp(raw.get("focus_x"), 0.0, 1.0, 0.5), 3)
    return {"layout": layout, "cam": cam, "focus_x": focus_x, "zooms": cleaned[:20], "marks": marks[:20]}


def has_effects(fx: dict | None) -> bool:
    return bool(fx) and (bool(fx.get("zooms")) or bool(fx.get("marks")) or fx.get("layout", "normal") != "normal")


def probe_dims(video_path: Path) -> tuple[int, int]:
    ffprobe = find_bin("ffprobe")
    if not ffprobe:
        return (1280, 720)
    proc = subprocess.run(
        [ffprobe, "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height",
         "-of", "csv=p=0:s=x", str(video_path)],
        capture_output=True, text=True, timeout=30,
    )
    try:
        w, h = proc.stdout.strip().splitlines()[0].split("x")[:2]
        return (int(w), int(h))
    except Exception:
        return (1280, 720)


def probe_fps(video_path: Path) -> float:
    ffprobe = find_bin("ffprobe")
    if not ffprobe:
        return 30.0
    proc = subprocess.run(
        [ffprobe, "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=r_frame_rate",
         "-of", "default=noprint_wrappers=1:nokey=1", str(video_path)],
        capture_output=True, text=True, timeout=30,
    )
    try:
        num, _, den = proc.stdout.strip().partition("/")
        fps = float(num) / float(den or 1)
        return fps if 5 <= fps <= 120 else 30.0
    except Exception:
        return 30.0


# ---------------------------------------------------------------------------
# PNGs de énfasis (Pillow)
# ---------------------------------------------------------------------------

def _make_circle_png(out_path: Path, diameter: int, color: str) -> bool:
    try:
        from PIL import Image, ImageDraw, ImageFilter
    except ImportError:
        return False
    d = max(40, int(diameter))
    stroke = max(6, d // 14)
    pad = stroke * 2
    size = d + pad * 2
    rgba = _hex_to_rgba(color)
    # Halo suave
    glow = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    ImageDraw.Draw(glow).ellipse((pad, pad, pad + d, pad + d), outline=rgba[:3] + (170,), width=stroke * 2)
    glow = glow.filter(ImageFilter.GaussianBlur(stroke * 0.9))
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    img.alpha_composite(glow)
    draw = ImageDraw.Draw(img)
    # Contorno negro fino para leer sobre cualquier fondo + anillo de color
    draw.ellipse((pad - 2, pad - 2, pad + d + 2, pad + d + 2), outline=(0, 0, 0, 200), width=stroke + 4)
    draw.ellipse((pad, pad, pad + d, pad + d), outline=rgba, width=stroke)
    img.save(out_path)
    return True


def _make_arrow_png(out_path: Path, length: int, color: str, angle_deg: float) -> tuple[bool, int, int]:
    """Flecha con la punta en el borde del lienzo. Devuelve (ok, tip_x, tip_y) en píxeles del PNG."""
    try:
        from PIL import Image, ImageDraw
    except ImportError:
        return (False, 0, 0)
    L = max(60, int(length))
    shaft = max(10, L // 9)
    head_len = int(L * 0.38)
    head_w = int(shaft * 3.2)
    W = L + 20
    H = head_w + 20
    base = Image.new("RGBA", (W, H), (0, 0, 0, 0))
    draw = ImageDraw.Draw(base)
    cy = H // 2
    tip = (W - 10, cy)
    rgba = _hex_to_rgba(color)
    shaft_end = tip[0] - head_len
    poly = [
        (10, cy - shaft // 2), (shaft_end, cy - shaft // 2), (shaft_end, cy - head_w // 2),
        tip, (shaft_end, cy + head_w // 2), (shaft_end, cy + shaft // 2), (10, cy + shaft // 2),
    ]
    draw.polygon(poly, fill=rgba, outline=(0, 0, 0, 230))
    draw.line(poly + [poly[0]], fill=(0, 0, 0, 230), width=4, joint="curve")
    rotated = base.rotate(angle_deg, resample=Image.BICUBIC, expand=True)
    # Calcula dónde quedó la punta tras rotar (rotación antihoraria alrededor del centro)
    a = math.radians(angle_deg)
    cx0, cy0 = W / 2, H / 2
    dx, dy = tip[0] - cx0, tip[1] - cy0
    rx = dx * math.cos(a) + dy * math.sin(a)
    ry = -dx * math.sin(a) + dy * math.cos(a)
    tip_x = int(rotated.width / 2 + rx)
    tip_y = int(rotated.height / 2 + ry)
    rotated.save(out_path)
    return (True, tip_x, tip_y)


# ---------------------------------------------------------------------------
# Paso 1: aplicar círculos/flechas y zooms sobre el corte original (16:9)
# ---------------------------------------------------------------------------

def _zoom_exprs(zooms: list[dict], ramp: float = 0.35) -> tuple[str, str, str]:
    """Expresiones de zoompan con entrada/salida suave para cada momento."""
    if not zooms:
        return "1", "0", "0"
    factors = []
    cx_expr = "0.5"
    cy_expr = "0.5"
    for z in reversed(zooms):
        a, b, s = z["t"], z["t"] + z["dur"], z["scale"]
        r = min(ramp, (b - a) / 2)
        # Curva suave (smoothstep) de 0→1 en la entrada y 1→0 en la salida
        p = f"clip(min((it-{a:.3f})/{r:.3f},({b:.3f}-it)/{r:.3f}),0,1)"
        ease = f"({p}*{p}*(3-2*{p}))"
        factors.append(f"if(between(it,{a:.3f},{b:.3f}),1+{s - 1:.3f}*{ease},1)")
        cx_expr = f"if(between(it,{a:.3f},{b:.3f}),{z['x']:.4f},{cx_expr})"
        cy_expr = f"if(between(it,{a:.3f},{b:.3f}),{z['y']:.4f},{cy_expr})"
    z_expr = factors[0]
    for f in factors[1:]:
        z_expr = f"max({z_expr},{f})"
    x_expr = f"clip({cx_expr}*iw-iw/zoom/2,0,iw-iw/zoom)"
    y_expr = f"clip({cy_expr}*ih-ih/zoom/2,0,ih-ih/zoom)"
    return z_expr, x_expr, y_expr


def apply_zoom_and_marks(
    raw_cut: Path,
    out_path: Path,
    fx: dict,
    logger: RunLogger | None = None,
) -> bool:
    """Genera un corte nuevo con énfasis y zooms. Si falla, el editor sigue con el corte original."""
    ffmpeg = find_bin("ffmpeg")
    zooms = fx.get("zooms") or []
    marks = fx.get("marks") or []
    if not ffmpeg or (not zooms and not marks):
        return False

    W, H = probe_dims(raw_cut)
    W -= W % 2
    H -= H % 2
    fps = probe_fps(raw_cut)
    work = out_path.parent
    extra_inputs: list[str] = []
    chains: list[str] = []
    cur = "[0:v]"
    tmp_files: list[Path] = []

    for i, m in enumerate(marks, start=1):
        png = work / f"_fx_mark_{i:02d}.png"
        tmp_files.append(png)
        px, py = m["x"] * W, m["y"] * H
        color = m.get("color", DEFAULT_COLOR)
        if m["type"] == "circle":
            diameter = int(m["size"] * H)
            if not _make_circle_png(png, diameter, color):
                continue
            from PIL import Image
            with Image.open(png) as im:
                pw, ph = im.size
            ox, oy = int(px - pw / 2), int(py - ph / 2)
        else:
            # La flecha entra desde el lado con más espacio y la punta toca el objetivo
            dir_x = 1 if m["x"] > 0.5 else -1
            dir_y = 1 if m["y"] > 0.5 else -1
            length = int(m["size"] * H * 1.3)
            ok, tx, ty = _make_arrow_png(png, length, color, _arrow_angle(dir_x, dir_y))
            if not ok:
                continue
            ox, oy = int(px - tx), int(py - ty)
        extra_inputs.extend(["-loop", "1", "-framerate", f"{fps:.3f}", "-i", str(png)])
        idx = len(extra_inputs) // 6
        a, b = m["t"], m["t"] + m["dur"]
        fade_out = max(a, b - 0.2)
        chains.append(
            f"[{idx}:v]format=rgba,fade=in:st={a:.2f}:d=0.18:alpha=1,"
            f"fade=out:st={fade_out:.2f}:d=0.2:alpha=1[mk{i}]"
        )
        nxt = f"[vm{i}]"
        chains.append(
            f"{cur}[mk{i}]overlay={ox}:{oy}:shortest=1:enable='between(t,{a:.2f},{b:.2f})'{nxt}"
        )
        cur = nxt

    if zooms:
        z_expr, x_expr, y_expr = _zoom_exprs(zooms)
        # zoompan se ve más suave si primero subimos la resolución (evita saltos de píxel)
        chains.append(
            f"{cur}scale={W * 2}:{H * 2}:flags=bicubic,"
            f"zoompan=z='{z_expr}':x='{x_expr}':y='{y_expr}':d=1:s={W}x{H}:fps={fps:.3f},setsar=1[vz]"
        )
        cur = "[vz]"

    if not chains:
        return False

    cmd = [
        ffmpeg, "-y",
        "-i", str(raw_cut),
        *extra_inputs,
        "-filter_complex", ";".join(chains),
        "-map", cur,
        "-map", "0:a?",
        "-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-pix_fmt", "yuv420p",
        "-c:a", "copy",
        str(out_path),
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=600)
    for f in tmp_files:
        f.unlink(missing_ok=True)
    if proc.returncode != 0 or not out_path.exists():
        if logger:
            logger.log("editor", f"No se pudieron aplicar zoom/énfasis: {proc.stderr[-260:]}")
        out_path.unlink(missing_ok=True)
        return False
    if logger:
        logger.log("editor", f"Efectos aplicados: {len(zooms)} zoom(s), {len(marks)} énfasis")
    return True


def _arrow_angle(dir_x: int, dir_y: int) -> float:
    """Ángulo PIL (antihorario, 0 = apunta a la derecha) para una flecha que viaja en dirección (dir_x, dir_y)."""
    # En pantalla y crece hacia abajo; PIL rota antihorario → invertimos y
    return math.degrees(math.atan2(-dir_y * 0.75, dir_x))


# ---------------------------------------------------------------------------
# Paso 2: diseños verticales para streamers con cámara
# ---------------------------------------------------------------------------

SPLIT_TOP_H = 1152  # 60 % arriba (juego), 40 % abajo (cámara)
SPLIT_BOTTOM_H = 1920 - SPLIT_TOP_H


def _cam_crop(cam: dict) -> str:
    return (
        f"crop=w='trunc(iw*{cam['w']:.4f}/2)*2':h='trunc(ih*{cam['h']:.4f}/2)*2':"
        f"x='iw*{cam['x']:.4f}':y='ih*{cam['y']:.4f}'"
    )


def layout_filter(fx: dict, src_dims: tuple[int, int], main_label: str, cam_label: str) -> tuple[str, dict]:
    """Devuelve (filtergraph que termina en [v0], posiciones de overlays) para el diseño elegido.

    main_label: video principal (ya con zoom/énfasis); cam_label: video original para recortar la cámara.
    """
    layout = fx.get("layout", "normal")
    cam = fx.get("cam") or CAM_PRESETS["arriba_der"]
    sw, sh = src_dims

    if layout == "split":
        fc = (
            f"{main_label}scale=1080:{SPLIT_TOP_H}:force_original_aspect_ratio=increase,"
            f"crop=1080:{SPLIT_TOP_H}:x='(iw-1080)*{fx.get('focus_x', 0.5):.3f}':y=0,setsar=1[top];"
            f"{cam_label}{_cam_crop(cam)},scale=1080:{SPLIT_BOTTOM_H}:force_original_aspect_ratio=increase,"
            f"crop=1080:{SPLIT_BOTTOM_H},setsar=1[bot];"
            f"[top][bot]vstack=inputs=2[stk];"
            f"color=c=0xFFE844:s=1080x8[seam];"
            f"[stk][seam]overlay=0:{SPLIT_TOP_H - 4}:shortest=1[v0]"
        )
        pos = {
            "badge": "(W-w)/2:60",
            "caption": f"(W-w)/2:{SPLIT_TOP_H}-h-40",
            "wm": f"W-w-36:{SPLIT_TOP_H}+30",
            "sub_y": "H-h-120",
        }
        return fc, pos

    if layout == "cam_big":
        cam_px_w = max(2.0, cam["w"] * sw)
        cam_px_h = max(2.0, cam["h"] * sh)
        cam_w = 820
        cam_h = int(min(620, max(360, cam_w * cam_px_h / cam_px_w)))
        cam_h -= cam_h % 2
        border = 8
        game_h = int(1080 * sh / max(1, sw))
        game_h -= game_h % 2
        top_block = 470  # espacio arriba para marca + gancho
        cam_y = top_block
        game_y = min(1920 - game_h - 160, cam_y + cam_h + border * 2 + 30)
        fc = (
            f"{main_label}split=2[mb][mf];"
            f"[mb]scale=1080:1920:force_original_aspect_ratio=increase,crop=1080:1920,"
            f"boxblur=24:4,eq=brightness=-0.14,setsar=1[bg];"
            f"[mf]scale=1080:{game_h},setsar=1[game];"
            f"{cam_label}{_cam_crop(cam)},scale={cam_w}:{cam_h}:force_original_aspect_ratio=increase,"
            f"crop={cam_w}:{cam_h},pad={cam_w + border * 2}:{cam_h + border * 2}:{border}:{border}:color=0xFFE844,"
            f"setsar=1[camb];"
            f"[bg][game]overlay=0:{game_y}[g1];"
            f"[g1][camb]overlay=(W-w)/2:{cam_y}[v0]"
        )
        pos = {
            "badge": "(W-w)/2:60",
            "caption": "(W-w)/2:150",
            "wm": f"W-w-36:{game_y}+20",
            "sub_y": "H-h-150",
        }
        return fc, pos

    return "", {}


# ---------------------------------------------------------------------------
# Zoom automático: acerca la cámara en los picos de emoción del audio
# ---------------------------------------------------------------------------

def _face_center(video_path: Path, t: float) -> tuple[float, float] | None:
    """Centro de la cara más grande en el segundo t (si OpenCV está instalado)."""
    try:
        import cv2  # type: ignore
    except Exception:
        return None
    ffmpeg = find_bin("ffmpeg")
    if not ffmpeg:
        return None
    frame = video_path.parent / f"_fx_face_{int(t * 10)}.jpg"
    subprocess.run(
        [ffmpeg, "-y", "-v", "error", "-ss", f"{t:.2f}", "-i", str(video_path), "-frames:v", "1", str(frame)],
        capture_output=True, timeout=60,
    )
    try:
        img = cv2.imread(str(frame))
        if img is None:
            return None
        gray = cv2.cvtColor(img, cv2.COLOR_BGR2GRAY)
        cascade = cv2.CascadeClassifier(cv2.data.haarcascades + "haarcascade_frontalface_default.xml")
        faces = cascade.detectMultiScale(gray, scaleFactor=1.15, minNeighbors=6, minSize=(40, 40))
        if len(faces) == 0:
            return None
        x, y, w, h = max(faces, key=lambda f: f[2] * f[3])
        H, W = gray.shape[:2]
        return ((x + w / 2) / W, (y + h / 2) / H)
    except Exception:
        return None
    finally:
        try:
            frame.unlink(missing_ok=True)
        except Exception:
            pass


# --- Cámara del streamer: detección y memoria por streamer ------------------

def _cams_path() -> Path:
    from .config import LOGS_DIR

    return LOGS_DIR / "camaras_streamers.json"


def load_streamer_cam(streamer_id: str) -> dict | None:
    if not streamer_id:
        return None
    try:
        import json

        data = json.loads(_cams_path().read_text(encoding="utf-8"))
        cam = data.get(streamer_id)
        return dict(cam) if isinstance(cam, dict) else None
    except Exception:
        return None


def save_streamer_cam(streamer_id: str, cam: dict | None, source: str = "manual") -> None:
    """Recuerda dónde está la cámara de cada streamer (manual pesa más que automático)."""
    if not streamer_id or not cam:
        return
    import json

    path = _cams_path()
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except Exception:
        data = {}
    prev = data.get(streamer_id) or {}
    if source == "auto" and prev.get("source") == "manual":
        return
    data[streamer_id] = {k: cam[k] for k in ("x", "y", "w", "h")} | {"source": source}
    path.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")


def _detect_faces(video_path: Path, times: list[float]) -> list[tuple[float, float, float, float]]:
    """Caras (cx, cy, w, h normalizados) encontradas en varios cuadros. Requiere OpenCV."""
    try:
        import cv2  # type: ignore
    except Exception:
        return []
    ffmpeg = find_bin("ffmpeg")
    if not ffmpeg or not hasattr(cv2, "CascadeClassifier"):
        return []  # OpenCV 5 ya no trae Haar; sin detector seguimos sin cámara
    cascade = cv2.CascadeClassifier(cv2.data.haarcascades + "haarcascade_frontalface_default.xml")
    found = []
    for t in times:
        frame = video_path.parent / f"_fx_face_{int(t * 10)}.jpg"
        subprocess.run(
            [ffmpeg, "-y", "-v", "error", "-ss", f"{t:.2f}", "-i", str(video_path), "-frames:v", "1", str(frame)],
            capture_output=True, timeout=60,
        )
        try:
            img = cv2.imread(str(frame))
            if img is None:
                continue
            gray = cv2.equalizeHist(cv2.cvtColor(img, cv2.COLOR_BGR2GRAY))
            H, W = gray.shape[:2]
            faces = cascade.detectMultiScale(gray, scaleFactor=1.1, minNeighbors=5, minSize=(max(24, W // 60),) * 2)
            for x, y, w, h in faces:
                found.append((float((x + w / 2) / W), float((y + h / 2) / H), float(w / W), float(h / H)))
        finally:
            try:
                frame.unlink(missing_ok=True)
            except Exception:
                pass
    return found


def detect_streamer_cam(video_path: Path, duration: float) -> dict | None:
    """Busca una cara pequeña que se repite en la misma zona (la webcam del streamer en una esquina)."""
    times = [duration * f for f in (0.1, 0.25, 0.4, 0.55, 0.7, 0.85)]
    faces = [f for f in _detect_faces(video_path, times) if f[2] < 0.22]
    best = None
    for cx, cy, w, h in faces:
        group = [f for f in faces if abs(f[0] - cx) < 0.06 and abs(f[1] - cy) < 0.08]
        if len(group) >= 3 and (best is None or len(group) > len(best)):
            best = group
    if not best:
        return None
    cx = sum(f[0] for f in best) / len(best)
    cy = sum(f[1] for f in best) / len(best)
    fw = sum(f[2] for f in best) / len(best)
    fh = sum(f[3] for f in best) / len(best)
    # Las webcams suelen ser 16:9 y ~5 veces más anchas que la cara
    w = min(0.45, max(0.15, fw * 5.5))
    h = w
    x = min(max(0.0, cx - w / 2), 1 - w)
    y = min(max(0.0, cy - h * 0.45), 1 - h)
    return {"x": round(x, 4), "y": round(y, 4), "w": round(w, 4), "h": round(h, 4)}


def auto_zoom_effects(
    raw_cut: Path,
    clip_duration: float,
    max_zooms: int = 3,
    scale: float = 1.5,
    logger: RunLogger | None = None,
    cam: dict | None = None,
    faces_only: bool = False,
) -> list[dict]:
    """Elige los momentos de mayor energía de audio y les pone zoom suave.

    Si se conoce la cámara del streamer, el momento más fuerte hace zoom a la cámara (su reacción).
    """
    from .clipper import compute_energy_profile

    energies = compute_energy_profile(raw_cut)
    if len(energies) < 6:
        return []
    dur = min(float(clip_duration or len(energies)), float(len(energies)))
    cands = [(e, i) for i, e in enumerate(energies) if 2.5 <= i <= dur - 3.0]
    if not cands:
        return []
    avg = sum(energies) / len(energies)
    cands.sort(reverse=True)
    picks: list[int] = []
    for e, i in cands:
        if picks and e < avg * 1.25:
            break
        if all(abs(i - p) >= 7 for p in picks):
            picks.append(i)
        if len(picks) >= max_zooms:
            break
    strongest = picks[0] if picks else None
    zooms = []
    for i in sorted(picks):
        t = max(0.0, i - 0.4)
        if cam and i == strongest:
            cx, cy = cam["x"] + cam["w"] / 2, cam["y"] + cam["h"] / 2
            zs = round(min(2.6, max(1.6, 0.85 / max(cam["w"], cam["h"] * 1.0))), 2)
            zooms.append({"t": round(t, 2), "dur": 2.6, "x": round(cx, 4), "y": round(cy, 4), "scale": zs})
            continue
        fc = _detect_faces(raw_cut, [float(i)])
        if cam:  # los demás zooms van al juego / escena, no a la webcam
            fc = [f for f in fc if not (cam["x"] <= f[0] <= cam["x"] + cam["w"] and cam["y"] <= f[1] <= cam["y"] + cam["h"])]
        if faces_only:
            fc = [f for f in fc if f[2] >= 0.08 and f[1] <= 0.65]
            if not fc:
                continue  # sin una cara clara no hay zoom
        cx, cy = (max(fc, key=lambda f: f[2])[:2]) if fc else (0.5, 0.42)
        zooms.append({"t": round(t, 2), "dur": 2.2, "x": round(cx, 4), "y": round(cy, 4), "scale": scale})
    if logger and zooms:
        momentos = ", ".join(("%.1fs (cámara)" if cam and abs(z["t"] - max(0.0, strongest - 0.4)) < 0.01 else "%.1fs") % z["t"] for z in zooms)
        logger.log("editor", f"Zoom automático en {momentos}")
    return zooms
