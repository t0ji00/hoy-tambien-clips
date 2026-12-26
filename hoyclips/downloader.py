"""Agente 2: Descarga de directos/VODs o importación de archivo local."""
from __future__ import annotations

import hashlib
import json
import re
import subprocess
import time
import unicodedata
from collections import deque
from dataclasses import replace
from pathlib import Path

from .config import DOWNLOADS_DIR, RunLogger, Settings, find_bin, load_streamers, write_progress
from .radar import StreamCandidate

_RAW_YT_ID_RE = re.compile(r"^[A-Za-z0-9_-]{11}$")


def _slug(text: str, max_len: int = 28) -> str:
    norm = unicodedata.normalize("NFKD", str(text or "")).encode("ascii", "ignore").decode("ascii")
    cleaned = re.sub(r"[^a-zA-Z0-9]+", "_", norm.lower()).strip("_")
    return cleaned[:max_len].strip("_") or "directo"


def _match_configured_streamer(name: str, channel_url: str = "") -> dict | None:
    target = (name or "").strip().lower()
    target_norm = re.sub(r"[^a-z0-9]+", "", target)
    if not target_norm:
        return None
    streamers = load_streamers()
    for s in streamers:  # primero, coincidencia exacta
        if target_norm in {re.sub(r"[^a-z0-9]+", "", str(s.get(k) or "").lower()) for k in ("id", "name", "handle")}:
            return s
    for s in streamers:
        candidates = [
            str(s.get("id") or "").lower(),
            str(s.get("name") or "").lower(),
            str(s.get("handle") or "").lstrip("@").lower(),
        ]
        for c in candidates:
            c_norm = re.sub(r"[^a-z0-9]+", "", c)
            if c_norm and (c_norm == target_norm or c_norm in target_norm or target_norm in c_norm):
                return s
    return None


def resolve_folder_metadata(folder: Path) -> dict:
    """Resuelve nombre real, handle y título desde metadata.json, source.info.json y streamers.json."""
    meta: dict = {}
    meta_path = folder / "metadata.json"
    if meta_path.exists():
        try:
            meta = json.loads(meta_path.read_text(encoding="utf-8"))
        except Exception:
            meta = {}

    info: dict = {}
    info_path = folder / "source.info.json"
    if info_path.exists():
        try:
            info = json.loads(info_path.read_text(encoding="utf-8"))
        except Exception:
            info = {}

    folder_name = folder.name
    is_demo = bool(meta.get("is_demo")) or folder_name.startswith("demo-")
    video_id = str(meta.get("id") or info.get("id") or folder_name.rsplit("_", 1)[-1]).strip()

    raw_uploader = str(meta.get("streamer_name") or "").strip()
    if not raw_uploader or raw_uploader == folder_name or (_RAW_YT_ID_RE.match(raw_uploader) and raw_uploader == video_id):
        raw_uploader = str(info.get("uploader") or info.get("channel") or "").strip()

    matched = _match_configured_streamer(raw_uploader)
    if matched:
        streamer_id = str(matched.get("id") or _slug(raw_uploader))
        streamer_name = str(matched.get("name") or raw_uploader)
        handle = str(matched.get("handle") or f"@{streamer_id}")
        tags = list(meta.get("tags") or matched.get("tags") or [streamer_id, "clips"])
    else:
        streamer_name = raw_uploader or "Directo"
        streamer_id = str(meta.get("streamer_id") or _slug(streamer_name))
        handle = str(meta.get("handle") or f"@{_slug(streamer_name)}")
        if handle == "@" or (video_id and _slug(video_id) == _slug(handle.lstrip("@"))):
            handle = f"@{_slug(streamer_name)}"
        tags = list(meta.get("tags") or [streamer_id, "clips", "hoytambien"])

    raw_title = str(meta.get("title") or "").strip()
    if not raw_title or raw_title.lower() == "source" or raw_title == folder_name:
        raw_title = str(info.get("title") or "").strip()
    title = raw_title or folder_name

    url = str(meta.get("url") or info.get("webpage_url") or "").strip()
    duration = float(meta.get("duration") or info.get("duration") or 0.0)

    return {
        "id": video_id,
        "streamer_id": streamer_id,
        "streamer_name": streamer_name,
        "handle": handle if handle.startswith("@") else f"@{handle}",
        "title": title,
        "url": url,
        "tags": tags,
        "is_demo": is_demo,
        "duration": duration,
    }

_PROGRESS_RE = re.compile(
    r"\[download\]\s+(\d+(?:\.\d+)?)%"
    r"(?:\s+of\s+~?\s*[\d.]+\s*\w+)?"
    r"(?:\s+at\s+([\d.]+\s*\w+/s))?"
    r"(?:\s+ETA\s+([\d:]+))?"
)
_FFMPEG_TIME_RE = re.compile(r"time=(\d+):(\d+):(\d+(?:\.\d+)?)")
_FFMPEG_SPEED_RE = re.compile(r"speed=\s*([\d.]+)x")


def _fmt_mmss(sec: float) -> str:
    sec = max(0, int(round(sec)))
    m, s = divmod(sec, 60)
    h, m = divmod(m, 60)
    return f"{h}:{m:02d}:{s:02d}" if h else f"{m:02d}:{s:02d}"


def generate_demo_video(out_path: Path, duration: int = 75, logger: RunLogger | None = None) -> Path:
    """Genera un video 16:9 sintético con picos de energía para probar el pipeline sin descargar."""
    ffmpeg = find_bin("ffmpeg")
    if not ffmpeg:
        raise RuntimeError("No se encontró ffmpeg instalado en el sistema.")
    out_path.parent.mkdir(parents=True, exist_ok=True)
    # Tonos y energía con picos claros en segundos 10, 32 y 56 para probar detección de clips
    audio_expr = (
        "0.08*sin(2*PI*220*t)"
        "+0.65*sin(2*PI*440*t)*between(t,10,16)"
        "+0.70*sin(2*PI*520*t)*between(t,32,39)"
        "+0.68*sin(2*PI*390*t)*between(t,56,63)"
    )
    cmd = [
        ffmpeg,
        "-y",
        "-f", "lavfi",
        "-i", f"testsrc2=size=1280x720:rate=30:duration={duration}",
        "-f", "lavfi",
        "-i", f"aevalsrc='{audio_expr}':s=44100:d={duration}",
        "-c:v", "libx264",
        "-preset", "veryfast",
        "-pix_fmt", "yuv420p",
        "-c:a", "aac",
        "-shortest",
        str(out_path),
    ]
    if logger:
        logger.log("descarga", f"Creando video de prueba local ({duration} s)...")
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=120)
    if proc.returncode != 0:
        raise RuntimeError(f"Error creando video demo: {proc.stderr[-300:]}")
    return out_path


def download_stream(
    candidate: StreamCandidate,
    settings: Settings,
    logger: RunLogger,
) -> tuple[Path, dict]:
    """Descarga un directo/VOD (acotado en duración y resolución) y guarda metadata."""
    legacy_dir = DOWNLOADS_DIR / candidate.id
    if candidate.is_demo or legacy_dir.exists():
        stream_dir = legacy_dir
    else:
        stream_dir = DOWNLOADS_DIR / f"{_slug(candidate.streamer_name)}_{candidate.id}"
    stream_dir.mkdir(parents=True, exist_ok=True)
    meta_path = stream_dir / "metadata.json"

    if candidate.is_demo:
        video_path = stream_dir / "source.mp4"
        if not video_path.exists():
            generate_demo_video(video_path, duration=75, logger=logger)
        meta = candidate.to_dict()
        meta["video_path"] = str(video_path)
        meta_path.write_text(json.dumps(meta, ensure_ascii=False, indent=2), encoding="utf-8")
        logger.log("descarga", f"Video demo listo: {video_path.name}")
        return video_path, meta

    # Guarda metadata.json antes de descargar para que el panel muestre nombre/título reales desde el inicio
    initial_meta = candidate.to_dict()
    meta_path.write_text(json.dumps(initial_meta, ensure_ascii=False, indent=2), encoding="utf-8")

    ytdlp = find_bin("yt-dlp")
    if not ytdlp:
        raise RuntimeError(
            "yt-dlp no está instalado. Ejecuta 'Instalar dependencias.command' para descargar enlaces."
        )

    out_tmpl = str(stream_dir / "source.%(ext)s")
    max_sec = max(60, settings.max_download_minutes * 60)
    fmt = f"bestvideo[height<={settings.download_max_height}][ext=mp4]+bestaudio[ext=m4a]/best[height<={settings.download_max_height}]/best"

    cmd = [
        ytdlp,
        "--no-playlist",
        "--newline",
        "--progress",
        "--merge-output-format", "mp4",
        "-f", fmt,
        "--download-sections", f"*0-{max_sec}",
        "--write-info-json",
        "-o", out_tmpl,
        candidate.url,
    ]
    if candidate.kind == "vivo":
        # Directo al aire: se graba en tiempo real el tramo que está pasando ahora
        max_sec = min(max_sec, 30 * 60)
        cmd = [
            ytdlp, "--no-playlist", "--newline", "--no-live-from-start",
            "-f", f"best[height<={settings.download_max_height}]/best",
            "--downloader", "ffmpeg", "--downloader-args", f"ffmpeg_o:-t {max_sec}",
            "--no-part", "--write-info-json", "-o", out_tmpl, candidate.url,
        ]
        settings = replace(settings, max_download_minutes=max_sec // 60)
    logger.log(
        "descarga",
        f"Descargando hasta {settings.max_download_minutes} min de {candidate.streamer_name}...",
    )
    write_progress(
        active=True,
        stage="descarga",
        percent=0.0,
        detail=f"Iniciando descarga de {candidate.streamer_name}...",
        streamer=candidate.streamer_name,
    )

    target_sec = float(max_sec)
    if candidate.duration and candidate.duration > 30:
        target_sec = min(target_sec, float(candidate.duration))

    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
    )
    tail: deque[str] = deque(maxlen=40)
    last_milestone = -1
    last_ff_write = 0.0
    assert proc.stdout is not None
    for raw_line in proc.stdout:
        line = raw_line.strip()
        if line:
            tail.append(line)
        m = _PROGRESS_RE.search(line)
        if m:
            pct = min(100.0, float(m.group(1)))
            speed = (m.group(2) or "").strip()
            eta = (m.group(3) or "").strip()
            write_progress(
                active=True,
                stage="descarga",
                percent=pct,
                detail=f"Descargando {candidate.streamer_name}",
                speed=speed,
                eta=eta,
                streamer=candidate.streamer_name,
            )
            milestone = int(pct // 10) * 10
            if milestone >= 10 and milestone > last_milestone:
                last_milestone = milestone
                extra = f" · {speed}" if speed else ""
                extra += f" · ETA {eta}" if eta else ""
                logger.log("descarga", f"Progreso: {pct:.1f}%{extra}")
            continue

        tm = _FFMPEG_TIME_RE.search(line)
        if tm:
            now_t = time.monotonic()
            hh, mm, ss = int(tm.group(1)), int(tm.group(2)), float(tm.group(3))
            elapsed = hh * 3600 + mm * 60 + ss
            pct = min(99.5, max(0.5, (elapsed / max(1.0, target_sec)) * 100.0))
            sm = _FFMPEG_SPEED_RE.search(line)
            speed_str = ""
            eta_str = ""
            if sm:
                spd = float(sm.group(1))
                if spd > 0.01:
                    speed_str = f"{spd:.1f}x"
                    eta_str = _fmt_mmss(max(0.0, target_sec - elapsed) / spd)
            if now_t - last_ff_write >= 0.8:
                last_ff_write = now_t
                write_progress(
                    active=True,
                    stage="descarga",
                    percent=pct,
                    detail=f"Descargando {candidate.streamer_name} ({_fmt_mmss(elapsed)} / {_fmt_mmss(target_sec)})",
                    speed=speed_str,
                    eta=eta_str,
                    streamer=candidate.streamer_name,
                )
            milestone = int(pct // 10) * 10
            if milestone >= 10 and milestone > last_milestone:
                last_milestone = milestone
                extra = f" · {speed_str}" if speed_str else ""
                extra += f" · ETA {eta_str}" if eta_str else ""
                logger.log("descarga", f"Progreso: {pct:.1f}% ({_fmt_mmss(elapsed)}/{_fmt_mmss(target_sec)}){extra}")
        elif "[Merger]" in line:
            write_progress(
                active=True,
                stage="descarga",
                percent=99.5,
                detail=f"Uniendo audio y video de {candidate.streamer_name}...",
                streamer=candidate.streamer_name,
            )

    rc = proc.wait(timeout=1800)
    if rc != 0:
        err_tail = " | ".join(list(tail)[-6:])
        raise RuntimeError(f"yt-dlp falló: {err_tail[-400:]}")

    write_progress(
        active=True,
        stage="descarga",
        percent=100.0,
        detail=f"Descarga completada: {candidate.streamer_name}",
        streamer=candidate.streamer_name,
    )

    video_path = stream_dir / "source.mp4"
    if not video_path.exists():
        matches = list(stream_dir.glob("source.*"))
        media_matches = [m for m in matches if m.suffix.lower() in {".mp4", ".mkv", ".webm", ".mov"}]
        if not media_matches:
            raise RuntimeError("No se encontró el video descargado en " + str(stream_dir))
        video_path = media_matches[0]

    info_path = stream_dir / "source.info.json"
    info = {}
    if info_path.exists():
        try:
            info = json.loads(info_path.read_text(encoding="utf-8"))
        except json.JSONDecodeError:
            info = {}

    meta = candidate.to_dict()
    if info.get("title"):
        meta["title"] = info["title"]
    if info.get("uploader"):
        meta["streamer_name"] = meta["streamer_name"] or info["uploader"]
    if info.get("duration"):
        meta["duration"] = float(info["duration"])
    meta["video_path"] = str(video_path)
    meta_path.write_text(json.dumps(meta, ensure_ascii=False, indent=2), encoding="utf-8")
    logger.log("descarga", f"Descargado: {video_path.name}")
    return video_path, meta


def import_local_file(file_path: Path, streamer_name: str, logger: RunLogger) -> tuple[StreamCandidate, Path, dict]:
    """Registra un video local existente como fuente para recortar clips."""
    if not file_path.exists():
        raise FileNotFoundError(f"No existe el archivo: {file_path}")
    dir_meta = resolve_folder_metadata(file_path.parent)
    folder_name = file_path.parent.name
    requested = (streamer_name or "").strip()
    if not requested or requested.lower() == "local" or requested == folder_name or _RAW_YT_ID_RE.match(requested):
        final_name = dir_meta["streamer_name"]
        final_id = dir_meta["streamer_id"]
        final_handle = dir_meta["handle"]
        final_tags = list(dir_meta["tags"])
    else:
        matched = _match_configured_streamer(requested)
        if matched:
            final_name = str(matched.get("name") or requested)
            final_id = str(matched.get("id") or _slug(final_name))
            final_handle = str(matched.get("handle") or f"@{final_id}")
            final_tags = list(matched.get("tags") or [final_id, "clips"])
        else:
            final_name = requested
            final_id = _slug(requested)
            final_handle = f"@{final_id}"
            final_tags = [final_id, "clips", "hoytambien"]

    digest = hashlib.sha1(str(file_path.resolve()).encode("utf-8")).hexdigest()[:10]
    src_vid_id = dir_meta["id"]
    if src_vid_id and not src_vid_id.startswith("local-") and src_vid_id != file_path.parent.name or (src_vid_id and _RAW_YT_ID_RE.match(src_vid_id)):
        cid = f"{_slug(final_name)}_{src_vid_id}"
    else:
        cid = f"{_slug(final_name)}_{digest}"

    final_title = dir_meta["title"] if dir_meta["title"] and dir_meta["title"] != folder_name else file_path.stem
    cand = StreamCandidate(
        id=cid,
        title=final_title,
        url=str(file_path.resolve()),
        streamer_id=final_id,
        streamer_name=final_name,
        handle=final_handle if final_handle.startswith("@") else f"@{final_handle}",
        platform="local",
        duration=float(dir_meta.get("duration") or 0.0),
        view_count=0,
        upload_date="",
        tags=final_tags,
    )
    meta = cand.to_dict()
    meta["video_path"] = str(file_path.resolve())
    meta["source_video_id"] = src_vid_id
    logger.log("descarga", f"Archivo local importado: {final_name} — {final_title[:60]}")
    return cand, file_path.resolve(), meta
