"""Panel web local de Hoy También Clips (estilo AutoClip).

Uso: python3 panel.py   →   http://localhost:8770
Totalmente independiente de Trendverso (puerto 8765).
"""
from __future__ import annotations

import json
import mimetypes
import os
import re
import shutil
import subprocess
import sys
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlparse

from hoyclips.config import (
    DOWNLOADS_DIR,
    JOBS_DIR,
    LOGS_DIR,
    OUTPUT_DIR,
    PAUSE_FILE,
    ROOT,
    Settings,
    ensure_dirs,
    find_bin,
    find_whisper_python,
    load_processed,
    load_queue,
    load_streamers,
    read_progress,
    save_streamers,
)
from hoyclips.comunidad import fetch_community_data, reply_facebook_comment, suggest_comment_replies
from hoyclips.downloader import resolve_folder_metadata
from hoyclips.horario import DEFAULT_PEAK_HOURS, analyze_peak_hours
from hoyclips.facebook import get_facebook_status
from hoyclips.llm import agy_available, gemini_available
from hoyclips import conexiones, facebook, tiktok, youtube
from hoyclips.piloto import Piloto, add_job, running_pids, summary as piloto_summary, update_state as piloto_update
from hoyclips.publisher import (
    resolve_source_path,
    retry_youtube_pending,
    save_clip_effects,
    save_reparto,
    update_clip_status,
    youtube_blocked_until,
    youtube_pending_clips,
)
from hoyclips.youtube import get_youtube_status

STAGES = ["radar", "descarga", "momentos", "editor", "publicador"]
LINE_RE = re.compile(r"^(\d\d:\d\d:\d\d)\s+(\S+)\s+(.*)$")

_JOB_LOCK = threading.Lock()
_JOBS: dict[str, dict] = {}


def _is_running() -> bool:
    with _JOB_LOCK:
        return any(j["proc"].poll() is None for j in _JOBS.values())


def _viva_externa(pdata: dict) -> bool:
    """Tarea lanzada antes de reiniciar el panel que sigue trabajando."""
    try:
        age = time.time() - time.mktime(time.strptime(pdata.get("updated_at", "")[:19], "%Y-%m-%dT%H:%M:%S"))
    except ValueError:
        return False
    return age < 5400 and read_progress().get("job_id") == pdata.get("job_id") and bool(running_pids())


def _jobs_snapshot() -> list[dict]:
    items: list[dict] = []
    seen: set[str] = set()
    with _JOB_LOCK:
        for job_id, info in sorted(_JOBS.items(), key=lambda kv: kv[1]["started_ts"], reverse=True):
            seen.add(job_id)
            proc = info["proc"]
            rc = proc.poll()
            alive = rc is None
            jfile = JOBS_DIR / f"{job_id}.json"
            pdata = {}
            if jfile.exists():
                try:
                    pdata = json.loads(jfile.read_text(encoding="utf-8"))
                except Exception:
                    pdata = {}
            items.append({
                "job_id": job_id,
                "label": info["label"],
                "mode": info["mode"],
                "active": alive,
                "rc": rc,
                "stage": pdata.get("stage") or ("radar" if alive else ""),
                "percent": pdata.get("percent"),
                "detail": pdata.get("detail") or ("Iniciando..." if alive else ("Completado" if rc == 0 else "Detenido / Error")),
                "speed": pdata.get("speed") or "",
                "eta": pdata.get("eta") or "",
                "streamer": pdata.get("streamer") or "",
                "stage_percents": pdata.get("stage_percents") or {s: 0.0 for s in STAGES},
                "updated_at": pdata.get("updated_at") or "",
            })

    # Incluye también tareas guardadas en disco de sesiones previas (para no perder rastro tras reinicio)
    if JOBS_DIR.exists():
        for jfile in sorted(JOBS_DIR.glob("*.json"), key=lambda p: p.stat().st_mtime, reverse=True)[:10]:
            job_id = jfile.stem
            if job_id in seen:
                continue
            try:
                pdata = json.loads(jfile.read_text(encoding="utf-8"))
            except Exception:
                continue
            was_active = bool(pdata.get("active"))
            viva = was_active and _viva_externa(pdata)
            items.append({
                "job_id": job_id,
                "label": pdata.get("streamer") or f"Tarea {job_id}",
                "mode": "history",
                "active": viva,
                "rc": None if viva else (-1 if was_active else 0),
                "cmd": pdata.get("cmd") or [],
                "stage": pdata.get("stage") or "",
                "percent": pdata.get("percent"),
                "detail": (pdata.get("detail") or "") + (" (interrumpida)" if was_active and not viva else ""),
                "speed": "",
                "eta": "",
                "streamer": pdata.get("streamer") or "",
                "stage_percents": pdata.get("stage_percents") or {s: 0.0 for s in STAGES},
                "updated_at": pdata.get("updated_at") or "",
            })
    return items


def _update_env_keys(updates: dict[str, str]) -> None:
    env_path = ROOT / ".env"
    if not env_path.exists():
        env_path = ROOT / ".env.example"
    lines = env_path.read_text(encoding="utf-8", errors="replace").splitlines()
    seen: set[str] = set()
    out: list[str] = []
    for line in lines:
        stripped = line.strip()
        if stripped and not stripped.startswith("#") and "=" in line:
            k = line.split("=", 1)[0].strip()
            if k in updates:
                out.append(f"{k}={updates[k]}")
                seen.add(k)
                continue
        out.append(line)
    for k, v in updates.items():
        if k not in seen:
            out.append(f"{k}={v}")
    (ROOT / ".env").write_text("\n".join(out) + "\n", encoding="utf-8")
    for k, v in updates.items():
        os.environ[k] = v


def _latest_log() -> tuple[Path | None, list[dict], dict[str, str]]:
    logs = sorted(LOGS_DIR.glob("*.log"), key=lambda p: p.stat().st_mtime, reverse=True)
    if not logs:
        return None, [], {s: "idle" for s in STAGES}
    path = logs[0]
    events = []
    states = {s: "idle" for s in STAGES}
    running = _is_running()

    for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
        m = LINE_RE.match(raw)
        if not m:
            continue
        ts, who, msg = m.group(1), m.group(2), m.group(3)
        events.append({"time": ts, "who": who, "msg": msg})
        if who in states and states[who] != "done":
            states[who] = "running" if running else "done"
        if who == "sistema" and msg.startswith("✓ "):
            stage = msg[2:].split(" ", 1)[0].strip()
            if stage in states:
                states[stage] = "done"

    return path, events[-60:], states


def _media_url(abs_path: str) -> str:
    if not abs_path:
        return ""
    try:
        p = Path(abs_path).resolve()
        rel = p.relative_to(OUTPUT_DIR.resolve())
        ver = int(p.stat().st_mtime) if p.exists() else 0
        return f"/media/{rel.as_posix()}?v={ver}"
    except Exception:
        return ""


def _source_url(rec: dict) -> str:
    """URL servible del directo original (para el editor visual de efectos)."""
    try:
        p = resolve_source_path(rec)
        if not p:
            return ""
        rel = p.resolve().relative_to(DOWNLOADS_DIR.resolve())
        return f"/source/{rel.as_posix()}"
    except Exception:
        return ""


def _read_json(handler: BaseHTTPRequestHandler) -> dict:
    length = int(handler.headers.get("Content-Length") or 0)
    if length <= 0:
        return {}
    raw = handler.rfile.read(length)
    return json.loads(raw.decode("utf-8"))


def _launch_job(body: dict) -> tuple[str, str]:
    """Lanza una corrida del pipeline en segundo plano."""
    mode = str(body.get("mode") or "auto").strip()
    cmd = [sys.executable, "-m", "hoyclips", "--mode", mode]
    label = "Búsqueda automática"
    if body.get("demo"):
        cmd.append("--demo")
        label = "Prueba demo"
    if mode == "url" and body.get("url"):
        cmd.extend(["--url", str(body["url"]).strip()])
        label = f"Enlace · {body.get('streamer') or 'Importado'}"
    if mode == "file" and body.get("file"):
        cmd.extend(["--file", str(body["file"]).strip()])
        st = str(body.get("streamer") or "Local").strip()
        if body.get("exclude_used"):
            label = f"Otros momentos · {st}"
        elif body.get("clean"):
            label = f"Rehacer (limpiar) · {st}"
        else:
            label = f"Rehacer edición · {st}"
    if body.get("streamer"):
        cmd.extend(["--streamer", str(body["streamer"]).strip()])
    if body.get("filter"):
        cmd.extend(["--filter", str(body["filter"]).strip()])
    if body.get("clean"):
        cmd.append("--clean")
    if body.get("exclude_used"):
        cmd.append("--exclude-used")
    if body.get("campaign"):
        cmd.extend(["--campaign", str(body["campaign"]).strip()])
        label = f"Campaña · {body.get('streamer') or 'Content Rewards'}"

    if PAUSE_FILE.exists():
        PAUSE_FILE.unlink(missing_ok=True)
    job_id = uuid.uuid4().hex[:8]
    env = os.environ.copy()
    env["HT_JOB_ID"] = job_id
    if body.get("piloto"):
        env["HT_PILOTO"] = "1"
        env["MAX_STREAMS_PER_RUN"] = "1"
        label = f"Piloto · {label}"
    JOBS_DIR.mkdir(parents=True, exist_ok=True)
    (JOBS_DIR / f"{job_id}.json").write_text(
        json.dumps({
            "job_id": job_id,
            "label": label,
            "mode": mode,
            "cmd": cmd,
            "active": True,
            "stage": "radar" if mode == "auto" else "descarga",
            "percent": 0.0,
            "detail": "Iniciando...",
            "stage_percents": {s: 0.0 for s in STAGES},
            "updated_at": time.strftime("%Y-%m-%dT%H:%M:%S"),
        }, ensure_ascii=False),
        encoding="utf-8",
    )
    proc = subprocess.Popen(cmd, cwd=str(ROOT), env=env)
    with _JOB_LOCK:
        _JOBS[job_id] = {
            "proc": proc,
            "label": label,
            "mode": mode,
            "cmd": cmd,
            "started_ts": time.time(),
        }
    if sys.platform == "darwin":
        # La Mac no se duerme sola mientras dura la tarea
        subprocess.Popen(["caffeinate", "-i", "-w", str(proc.pid)])
    return job_id, label


PILOTO = Piloto(lambda body: _launch_job(body)[0], _is_running)


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt: str, *args) -> None:  # silencioso
        return

    def _send_json(self, payload: dict | list, code: int = 200) -> None:
        data = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _serve_media(self, rel_path: str, base: Path | None = None) -> None:
        base = base or OUTPUT_DIR
        target = (base / unquote(rel_path)).resolve()
        if not str(target).startswith(str(base.resolve())) or not target.is_file():
            self.send_error(404, "Archivo no encontrado")
            return
        ctype = mimetypes.guess_type(target.name)[0] or "application/octet-stream"
        size = target.stat().st_size
        range_hdr = self.headers.get("Range")
        if range_hdr and range_hdr.startswith("bytes="):
            start_s, _, end_s = range_hdr[6:].partition("-")
            start = int(start_s) if start_s else 0
            end = int(end_s) if end_s else size - 1
            # Directos de varias horas: entrega por bloques para no cargar GB en memoria
            end = min(end, size - 1, start + 8 * 1024 * 1024 - 1)
            length = max(0, end - start + 1)
            self.send_response(206)
            self.send_header("Content-Type", ctype)
            self.send_header("Accept-Ranges", "bytes")
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
            self.send_header("Content-Length", str(length))
            self.end_headers()
            with target.open("rb") as fh:
                fh.seek(start)
                left = length
                while left > 0:
                    chunk = fh.read(min(65536, left))
                    if not chunk:
                        break
                    self.wfile.write(chunk)
                    left -= len(chunk)
            return

        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Length", str(size))
        self.end_headers()
        with target.open("rb") as fh:
            while chunk := fh.read(65536):
                self.wfile.write(chunk)

    def do_GET(self) -> None:
        parsed = urlparse(self.path)
        path = parsed.path

        if path in {"/", "/index.html"}:
            html_path = ROOT / "panel.html"
            data = html_path.read_bytes()
            self.send_response(200)
            self.send_header("Content-Type", "text/html; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return

        if path in {"/favicon.png", "/favicon.ico"}:
            logo_path = ROOT / "marca" / "logo_hoy_tambien.png"
            if not logo_path.exists():
                self.send_error(404, "Favicon no encontrado")
                return
            data = logo_path.read_bytes()
            self.send_response(200)
            self.send_header("Content-Type", "image/png")
            self.send_header("Cache-Control", "public, max-age=86400")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return

        if path.startswith("/media/"):
            self._serve_media(path[len("/media/"):])
            return

        if path.startswith("/source/"):
            self._serve_media(path[len("/source/"):], DOWNLOADS_DIR)
            return

        if path == "/api/estado":
            settings = Settings.load()
            log_path, events, stages = _latest_log()
            jobs = _jobs_snapshot()
            progress = read_progress()
            running = _is_running() or bool(progress.get("active"))
            stage_percents = {s: 0.0 for s in STAGES}
            if running:
                stored = (jobs[0]["stage_percents"] if jobs else progress.get("stage_percents")) or {}
                for s in STAGES:
                    if stages[s] == "done":
                        stage_percents[s] = 100.0
                    else:
                        stage_percents[s] = float(stored.get(s) or 0.0)
                active_stg = jobs[0]["stage"] if jobs and jobs[0]["active"] else progress.get("stage")
                if active_stg in stages:
                    stages[active_stg] = "running"
            else:
                # Si está detenido y no completó toda la corrida, muestra 0% limpio en lugar de 100% viejo
                all_done = stages.get("publicador") == "done"
                if all_done:
                    for s in STAGES:
                        stage_percents[s] = 100.0
                else:
                    stages = {s: "idle" for s in STAGES}
                    stage_percents = {s: 0.0 for s in STAGES}
            queue = load_queue()
            processed = load_processed()
            cut_24h = time.time() - 86400.0
            clips_24h = 0
            for c in queue:
                ts_vals = [c.get("updated_at"), c.get("created_at")] + [
                    l.get("at") for l in (c.get("publish_log") or []) if l.get("at")
                ]
                latest_epoch = 0.0
                for raw_ts in ts_vals:
                    if not raw_ts:
                        continue
                    try:
                        from datetime import datetime as _dt

                        parsed_dt = _dt.fromisoformat(str(raw_ts).replace("Z", "+00:00"))
                        ep = parsed_dt.timestamp()
                        if ep > latest_epoch:
                            latest_epoch = ep
                    except Exception:
                        continue
                if latest_epoch >= cut_24h:
                    clips_24h += 1
            self._send_json({
                "channel_name": settings.channel_name,
                "channel_handle": settings.channel_handle,
                "running": running,
                "jobs": jobs,
                "progress": progress,
                "stage_percents": stage_percents,
                "stages": stages,
                "models": {
                    "llm_backend": settings.llm_backend,
                    "agy_model": settings.agy_model,
                    "claude_model": settings.claude_code_model,
                    "gemini_model": settings.gemini_model,
                    "whisper_model": settings.whisper_model,
                    "voice_provider": (
                        "none"
                        if not settings.enable_voiceover
                        else (os.environ.get("VOICE_PROVIDER") or "elevenlabs").strip().lower()
                    ),
                    "auto_publish": settings.auto_publish,
                    "auto_debate_comment": os.environ.get("AUTO_DEBATE_COMMENT", "true").strip().lower() not in {"0", "false", "no"},
                    "block_high_copyright": os.environ.get("BLOCK_HIGH_COPYRIGHT", "false").strip().lower() in {"1", "true", "yes"},
                },
                "stage_order": STAGES,
                "log_file": log_path.name if log_path else None,
                "events": events,
                "counts": {
                    "pendientes": sum(1 for c in queue if c.get("status") == "pendiente_revision"),
                    "aprobados": sum(1 for c in queue if c.get("status") in {"aprobado", "programado"}),
                    "publicados_prueba": sum(1 for c in queue if c.get("status") == "publicado_prueba"),
                    "publicados": sum(1 for c in queue if c.get("status") in {"publicado", "publicado_prueba"}),
                    "clips_24h": clips_24h,
                    "total_clips": len(queue),
                    "directos_procesados": len(processed),
                },
                "tools": {
                    "ffmpeg": bool(find_bin("ffmpeg")),
                    "yt_dlp": bool(find_bin("yt-dlp")),
                    "whisper": bool(find_whisper_python() or find_bin("whisper")),
                    "agy": agy_available(),
                    "claude": bool(find_bin("claude")),
                },
                "facebook": get_facebook_status(),
                "youtube": get_youtube_status(),
                "dry_run": settings.publish_dry_run,
                "platforms": settings.publish_platforms,
                "clip_layout": settings.clip_layout,
            })
            return

        if path == "/api/descargados":
            items = []
            queue = load_queue()
            if DOWNLOADS_DIR.exists():
                for folder in sorted(DOWNLOADS_DIR.iterdir(), key=lambda p: p.stat().st_mtime, reverse=True):
                    if not folder.is_dir():
                        continue
                    vid = next(
                        (m for m in folder.glob("source.*") if m.suffix.lower() in {".mp4", ".mkv", ".webm", ".mov"}),
                        None,
                    )
                    if not vid:
                        continue
                    meta = resolve_folder_metadata(folder)
                    vid_resolved = str(vid.resolve())
                    dir_counts = set()
                    for candidate_out in (OUTPUT_DIR / folder.name, OUTPUT_DIR / meta["id"]):
                        if candidate_out.exists():
                            for cp in candidate_out.glob("clip_*.mp4"):
                                dir_counts.add(str(cp.resolve()))
                    for qitem in queue:
                        if qitem.get("source_url") == vid_resolved:
                            vp = qitem.get("video_path")
                            if vp:
                                dir_counts.add(str(Path(vp).resolve()))
                    items.append({
                        "id": folder.name,
                        "streamer_name": meta["streamer_name"],
                        "handle": meta["handle"],
                        "title": meta["title"],
                        "is_demo": meta["is_demo"],
                        "size_mb": round(vid.stat().st_size / (1024 * 1024), 1),
                        "file_path": vid_resolved,
                        "clips_count": len(dir_counts),
                    })
            self._send_json({"downloads": items})
            return

        if path == "/api/streamers":
            self._send_json({"streamers": load_streamers()})
            return

        if path == "/api/campanas":
            from hoyclips.campanas import load_campaigns, load_state

            data = load_campaigns()
            state = load_state()
            for c in data.get("campanas", []):
                c["material"] = (state.get(c["id"]) or {}).get("material", "")
            self._send_json(data)
            return

        if path == "/api/conexiones":
            self._send_json({"redes": conexiones.summary()})
            return

        if path == "/api/comunidad":
            qs = parse_qs(parsed.query)
            refresh = qs.get("refresh", ["0"])[0].lower() in {"1", "true", "yes"}
            self._send_json(fetch_community_data(force=refresh))
            return

        if path == "/api/horario":
            pi = piloto_summary()
            data = analyze_peak_hours()
            self._send_json({
                **data,
                "usar_horas_pico": bool(pi.get("usar_horas_pico")),
                "horas_pico": list(pi.get("horas_pico") or DEFAULT_PEAK_HOURS),
            })
            return

        if path == "/api/campanas/tracker":
            from hoyclips.campanas import campaigns_tracker

            self._send_json(campaigns_tracker(load_queue()))
            return

        if path == "/api/piloto":
            self._send_json(piloto_summary())
            return

        if path == "/api/fuentes":
            Settings.load()
            from hoyclips.radar import content_sources

            kinds, days = content_sources()
            self._send_json({"fuentes": ",".join(sorted(kinds)), "dias": days})
            return

        if path == "/api/youtube/pendientes":
            blocked = youtube_blocked_until()
            self._send_json({
                "pendientes": len(youtube_pending_clips()),
                "bloqueado_hasta": blocked.strftime("%d/%m %I:%M %p") if blocked else "",
            })
            return

        if path == "/api/clips":
            items = []
            for rec in load_queue():
                copy = dict(rec)
                copy["video_url"] = _media_url(rec.get("video_path", ""))
                copy["cover_url"] = _media_url(rec.get("cover_path", ""))
                copy["source_media_url"] = _source_url(rec)
                try:
                    from hoyclips.effects import load_streamer_cam

                    copy["streamer_cam"] = load_streamer_cam(str(rec.get("streamer_id") or ""))
                except Exception:
                    copy["streamer_cam"] = None
                items.append(copy)
            self._send_json({"clips": items})
            return

        self.send_error(404, "Ruta no encontrada")

    def do_POST(self) -> None:
        global _CURRENT_PROC
        parsed = urlparse(self.path)
        path = parsed.path
        settings = Settings.load()

        # Solo el propio panel puede dar órdenes: otra web abierta en el navegador, no
        origen = self.headers.get("Origin")
        if origen and urlparse(origen).netloc != self.headers.get("Host") or (
            (self.headers.get("Host") or "").rsplit(":", 1)[0] not in {"localhost", "127.0.0.1"}
        ):
            self._send_json({"ok": False, "error": "Origen no permitido"}, 403)
            return

        try:
            body = _read_json(self)
        except json.JSONDecodeError:
            self._send_json({"ok": False, "error": "JSON inválido"}, 400)
            return

        if path == "/api/streamers/toggle":
            sid = str(body.get("id") or "").strip()
            streamers = load_streamers()
            found = False
            for s in streamers:
                if s.get("id") == sid:
                    s["enabled"] = not bool(s.get("enabled", False))
                    found = True
                    break
            if not found:
                self._send_json({"ok": False, "error": "Streamer no encontrado"}, 404)
                return
            save_streamers(streamers)
            self._send_json({"ok": True, "streamers": streamers})
            return

        if path == "/api/streamers/delete":
            sid = str(body.get("id") or "").strip()
            streamers = load_streamers()
            new_list = [s for s in streamers if s.get("id") != sid]
            if len(new_list) == len(streamers):
                self._send_json({"ok": False, "error": "Streamer no encontrado"}, 404)
                return
            save_streamers(new_list)
            self._send_json({"ok": True, "streamers": new_list})
            return

        if path == "/api/streamers/add":
            name = str(body.get("name") or "").strip()
            if not name:
                self._send_json({"ok": False, "error": "Falta el nombre del streamer"}, 400)
                return
            sid = re.sub(r"[^a-z0-9]+", "", name.lower()) or "streamer"
            streamers = load_streamers()
            if any(s.get("id") == sid for s in streamers):
                self._send_json({"ok": False, "error": "Ese streamer ya existe"}, 409)
                return
            handle = str(body.get("handle") or f"@{sid}").strip()
            channel_url = str(body.get("channel_url") or "").strip()
            search_query = str(body.get("search_query") or f"{name} directo completo").strip()
            streamers.append({
                "id": sid,
                "name": name,
                "handle": handle if handle.startswith("@") else f"@{handle}",
                "language": str(body.get("language") or "es"),
                "platforms": ["youtube", "twitch"],
                "search_query": search_query,
                "channel_url": channel_url,
                "enabled": True,
                "priority": 2,
                "tags": [sid, "clips", "viral"],
            })
            save_streamers(streamers)
            self._send_json({"ok": True, "streamers": streamers})
            return

        if path == "/api/clips/efectos":
            clip_id = str(body.get("clip_id") or "").strip()
            try:
                updated = save_clip_effects(
                    clip_id,
                    body.get("effects") or {},
                    apply_layout_to_stream=bool(body.get("apply_layout_to_stream")),
                )
                if body.get("render"):
                    updated = update_clip_status(clip_id, "re_editar", settings)
                self._send_json({"ok": True, "clip": updated})
            except Exception as exc:
                self._send_json({"ok": False, "error": str(exc)}, 400)
            return

        if path == "/api/clips/accion":
            clip_id = str(body.get("clip_id") or "").strip()
            action = str(body.get("action") or "").strip()
            try:
                updated = update_clip_status(clip_id, action, settings)
                self._send_json({"ok": True, "clip": updated})
            except Exception as exc:
                self._send_json({"ok": False, "error": str(exc)}, 400)
            return

        if path.startswith("/api/conexiones/"):
            accion = path.rsplit("/", 1)[1]
            red = str(body.get("red") or "")
            if red not in conexiones.REDES:
                self._send_json({"ok": False, "error": "Red no válida"}, 400)
                return
            res: dict = {"ok": True}
            try:
                if accion == "comprobar":
                    res = conexiones.check(red)
                elif accion == "activar":
                    on = bool(body.get("activo"))
                    if red == "tiktok":
                        tiktok.set_active(on)
                    else:
                        redes = [p for p in settings.publish_platforms if p != red] + ([red] if on else [])
                        _update_env_keys({"PUBLISH_PLATFORMS": ",".join(redes)})
                elif accion == "desconectar":
                    if red == "tiktok":
                        tiktok.disconnect()
                    elif red == "youtube":
                        youtube.disconnect()
                    else:
                        _update_env_keys({"META_PAGE_ACCESS_TOKEN": ""})
                    conexiones.check(red)
                elif accion == "conectar" and red == "tiktok":
                    tiktok.connect(str(body.get("clave") or ""))
                    conexiones.check(red)
                elif accion == "conectar" and red == "youtube":
                    subprocess.Popen([sys.executable, "-m", "hoyclips.youtube"], cwd=str(ROOT))
                elif accion == "conectar":
                    pid, clave = re.sub(r"\D", "", str(body.get("pagina") or "")), str(body.get("clave") or "").strip()
                    if not pid or not clave or re.search(r"\s", clave):
                        raise ValueError("Falta el número de la página o la clave.")
                    facebook._get(pid, clave, fields="name")  # se guarda solo si funciona
                    _update_env_keys({"META_PAGE_ID": pid, "META_PAGE_ACCESS_TOKEN": clave})
                    conexiones.check(red)
                else:
                    raise ValueError("Acción no válida")
            except Exception as exc:
                res = {"ok": False, "error": str(exc)[:240]}
            self._send_json({**res, "redes": conexiones.summary()})
            return

        if path == "/api/comunidad/sugerir-respuesta":
            try:
                res = suggest_comment_replies(
                    str(body.get("text") or ""),
                    video_title=str(body.get("video_title") or ""),
                    streamer_name=str(body.get("streamer_name") or ""),
                    platform=str(body.get("platform") or "facebook"),
                )
                self._send_json({"ok": True, **res})
            except Exception as exc:
                self._send_json({"ok": False, "error": str(exc)[:220]}, 400)
            return

        if path == "/api/comunidad/responder":
            plat = str(body.get("platform") or "").strip().lower()
            if plat != "facebook":
                self._send_json({
                    "ok": False,
                    "error": "En YouTube debes responder directamente en el enlace (copia la respuesta y ábrelo).",
                }, 400)
                return
            try:
                res = reply_facebook_comment(str(body.get("comment_id") or ""), str(body.get("message") or ""))
                self._send_json({"ok": True, **res})
            except Exception as exc:
                self._send_json({"ok": False, "error": str(exc)[:240]}, 400)
            return

        if path == "/api/comunidad/parte2":
            clip_id = str(body.get("clip_id") or "").strip()
            target = next((c for c in load_queue() if c.get("clip_id") == clip_id), None)
            if not target:
                self._send_json({"ok": False, "error": "Clip no encontrado en la cola."}, 404)
                return
            src_local = resolve_source_path(target)
            st_name = str(target.get("streamer_name") or "Streamer")
            if src_local:
                job_id, label = _launch_job({
                    "mode": "file",
                    "file": str(src_local),
                    "streamer": st_name,
                    "exclude_used": True,
                })
                self._send_json({"ok": True, "job_id": job_id, "label": label})
                return
            src_url = str(target.get("source_url") or "")
            if src_url.startswith("http"):
                job_id, label = _launch_job({
                    "mode": "url",
                    "url": src_url,
                    "streamer": st_name,
                    "exclude_used": True,
                })
                self._send_json({"ok": True, "job_id": job_id, "label": label})
                return
            self._send_json({"ok": False, "error": "No hay video fuente local ni enlace disponible para Parte 2."}, 404)
            return

        if path == "/api/piloto":
            cambios: dict = {}
            if "activo" in body:
                cambios["activo"] = bool(body["activo"])
                cambios["no_buscar_antes"] = ""
                cambios["fallos_seguidos"] = 0
                cambios["estado"] = "Encendido; reviso en unos segundos." if body["activo"] else "Apagado."
            try:
                if "separacion_min" in body:
                    cambios["separacion_min"] = max(0, min(720, int(body["separacion_min"])))
                if "max_dia" in body:
                    cambios["max_dia"] = max(1, min(50, int(body["max_dia"])))
                if "usar_horas_pico" in body:
                    cambios["usar_horas_pico"] = bool(body["usar_horas_pico"])
                if "horas_pico" in body and isinstance(body["horas_pico"], list):
                    hrs = sorted({int(h) for h in body["horas_pico"] if 0 <= int(h) <= 23})
                    cambios["horas_pico"] = hrs or list(DEFAULT_PEAK_HOURS)
            except (TypeError, ValueError):
                self._send_json({"ok": False, "error": "Valor no válido"}, 400)
                return
            piloto_update(**cambios)
            if "reparto" in body:
                save_reparto(bool(body["reparto"]))
            if body.get("trabajo"):
                add_job(dict(body["trabajo"]))
            if body.get("activo") or body.get("revisar"):
                PILOTO.wake()
            self._send_json({"ok": True, **piloto_summary()})
            return

        if path == "/api/ejecutar":
            job_id, label = _launch_job(body)
            self._send_json({"ok": True, "started": True, "job_id": job_id, "label": label})
            return

        if path == "/api/reanudar":
            job_id = str(body.get("job_id") or "").strip()
            if not job_id:
                self._send_json({"ok": False, "error": "Falta job_id"}, 400)
                return
            jfile = JOBS_DIR / f"{job_id}.json"
            pdata = {}
            if jfile.exists():
                try:
                    pdata = json.loads(jfile.read_text(encoding="utf-8"))
                except Exception:
                    pdata = {}
            with _JOB_LOCK:
                info = _JOBS.get(job_id)
                cmd = (info.get("cmd") if info else None) or pdata.get("cmd")
                label = (info.get("label") if info else None) or pdata.get("label") or f"Tarea {job_id}"
                mode = (info.get("mode") if info else None) or pdata.get("mode") or "auto"
                if info and info["proc"].poll() is None:
                    self._send_json({"ok": False, "error": "La tarea ya está en ejecución."}, 409)
                    return
            if not cmd:
                cmd = [sys.executable, "-m", "hoyclips", "--mode", "auto"]
            if PAUSE_FILE.exists():
                PAUSE_FILE.unlink(missing_ok=True)
            env = os.environ.copy()
            env["HT_JOB_ID"] = job_id
            pdata["active"] = True
            pdata["cmd"] = cmd
            pdata["label"] = label
            pdata["mode"] = mode
            pdata["detail"] = "Reanudando..."
            pdata["updated_at"] = time.strftime("%Y-%m-%dT%H:%M:%S")
            jfile.write_text(json.dumps(pdata, ensure_ascii=False), encoding="utf-8")
            proc = subprocess.Popen(cmd, cwd=str(ROOT), env=env)
            with _JOB_LOCK:
                _JOBS[job_id] = {
                    "proc": proc,
                    "label": label,
                    "mode": mode,
                    "cmd": cmd,
                    "started_ts": time.time(),
                }
            self._send_json({"ok": True, "resumed": True, "job_id": job_id})
            return

        if path == "/api/modelos":
            llm_backend = str(body.get("llm_backend") or "agy").strip().lower()
            llm_model = str(body.get("model") or body.get("claude_model") or "gemini-helium-medium").strip().lower()
            whisper_model = str(body.get("whisper_model") or "small").strip().lower()
            if llm_backend not in {"agy", "claude_code", "gemini", "none"}:
                self._send_json({"ok": False, "error": "Backend no válido"}, 400)
                return
            if llm_backend == "claude_code" and llm_model not in {"haiku", "sonnet", "opus"}:
                self._send_json({"ok": False, "error": "Modelo Claude no válido"}, 400)
                return
            if llm_backend == "gemini" and not llm_model.startswith("gemini-"):
                self._send_json({"ok": False, "error": "Modelo Gemini no válido"}, 400)
                return
            if whisper_model not in {"tiny", "base", "small", "medium", "large-v3-turbo"}:
                self._send_json({"ok": False, "error": "Modelo Whisper no válido"}, 400)
                return
            voice_provider = str(body.get("voice_provider") or "").strip().lower()
            auto_publish_raw = body.get("auto_publish")
            updates = {
                "LLM_BACKEND": llm_backend,
                "WHISPER_MODEL": whisper_model,
            }
            if auto_publish_raw is not None:
                updates["AUTO_PUBLISH"] = "true" if auto_publish_raw else "false"
            if "auto_debate_comment" in body:
                updates["AUTO_DEBATE_COMMENT"] = "true" if body.get("auto_debate_comment") else "false"
            if "block_high_copyright" in body:
                updates["BLOCK_HIGH_COPYRIGHT"] = "true" if body.get("block_high_copyright") else "false"
            if voice_provider == "none":
                updates["ENABLE_VOICEOVER"] = "false"
            elif voice_provider in {"elevenlabs", "edge"}:
                updates["ENABLE_VOICEOVER"] = "true"
                updates["VOICE_PROVIDER"] = voice_provider
            if llm_backend == "agy":
                updates["AGY_MODEL"] = llm_model
            elif llm_backend == "claude_code":
                updates["CLAUDE_CODE_MODEL"] = llm_model
            elif llm_backend == "gemini":
                updates["GEMINI_MODEL"] = llm_model
            _update_env_keys(updates)
            self._send_json({
                "ok": True,
                "models": {
                    "llm_backend": llm_backend,
                    "model": llm_model,
                    "whisper_model": whisper_model,
                    "voice_provider": voice_provider or "elevenlabs",
                },
            })
            return

        if path == "/api/descargados/eliminar":
            dl_id = str(body.get("id") or "").strip()
            if not dl_id or "/" in dl_id or ".." in dl_id:
                self._send_json({"ok": False, "error": "ID de descarga no válido"}, 400)
                return
            target = (DOWNLOADS_DIR / dl_id).resolve()
            if not str(target).startswith(str(DOWNLOADS_DIR.resolve())) or not target.is_dir():
                self._send_json({"ok": False, "error": "Descarga no encontrada"}, 404)
                return
            shutil.rmtree(target)
            self._send_json({"ok": True, "deleted": dl_id})
            return

        if path == "/api/campanas/actualizar":
            try:
                import importlib

                import hoyclips.campanas as _cr

                importlib.reload(_cr)  # toma cambios del filtro sin reiniciar el panel
                data = _cr.refresh_campaigns()
                self._send_json({"ok": True, "total": data["total_publicas"], "elegidas": len(data["campanas"])})
            except Exception as exc:
                self._send_json({"ok": False, "error": f"No se pudo leer Content Rewards: {exc}"}, 502)
            return

        if path == "/api/campanas/material":
            from hoyclips.campanas import set_material

            cid = str(body.get("id") or "").strip()
            url = str(body.get("url") or "").strip()
            if not cid or not url.startswith("http"):
                self._send_json({"ok": False, "error": "Falta la campaña o el enlace del material"}, 400)
                return
            self._send_json({"ok": True, "estado": set_material(cid, url)})
            return

        if path == "/api/fuentes":
            fuentes = str(body.get("fuentes") or "directos,videos").strip().lower()
            if fuentes not in {"directos,videos", "directos", "videos"}:
                self._send_json({"ok": False, "error": "Fuente no válida"}, 400)
                return
            try:
                dias = max(7, min(365, int(body.get("dias") or 60)))
            except ValueError:
                dias = 60
            _update_env_keys({"CONTENT_SOURCES": fuentes, "VIDEO_MAX_AGE_DAYS": str(dias)})
            os.environ["CONTENT_SOURCES"] = fuentes
            os.environ["VIDEO_MAX_AGE_DAYS"] = str(dias)
            self._send_json({"ok": True, "fuentes": fuentes, "dias": dias})
            return

        if path == "/api/youtube/reintentar":
            try:
                n = max(1, min(6, int(body.get("max") or 3)))
                res = retry_youtube_pending(settings, max_items=n)
                self._send_json({"ok": True, **res})
            except Exception as exc:
                self._send_json({"ok": False, "error": str(exc)}, 400)
            return

        if path == "/api/youtube/conectar":
            cmd = [sys.executable, "-m", "hoyclips.youtube"]
            subprocess.Popen(cmd, cwd=str(ROOT))
            self._send_json({"ok": True, "started": True})
            return

        if path == "/api/parar":
            job_id = str(body.get("job_id") or "").strip()
            with _JOB_LOCK:
                if job_id and job_id in _JOBS:
                    info = _JOBS[job_id]
                    if info["proc"].poll() is None:
                        info["proc"].terminate()
                    else:
                        _JOBS.pop(job_id, None)
                        (JOBS_DIR / f"{job_id}.json").unlink(missing_ok=True)
                elif job_id:
                    (JOBS_DIR / f"{job_id}.json").unlink(missing_ok=True)
                else:
                    piloto_update(activo=False, estado="Apagado al detener todo.")
                    PAUSE_FILE.write_text("pausa solicitada desde el panel\n", encoding="utf-8")
                    for info in _JOBS.values():
                        if info["proc"].poll() is None:
                            info["proc"].terminate()
            self._send_json({"ok": True})
            return

        self.send_error(404, "Ruta no encontrada")


def main() -> None:
    ensure_dirs()
    settings = Settings.load()
    server = ThreadingHTTPServer(("127.0.0.1", settings.port), Handler)
    print(f"Hoy También Clips panel en http://localhost:{settings.port}")
    PILOTO.start()
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
