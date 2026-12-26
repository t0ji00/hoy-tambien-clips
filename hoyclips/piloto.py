"""Piloto automático: el agente vigilante de Hoy También Clips.

Cada 5 minutos revisa el flujo y procesa UN solo material a la vez:
  1. Si hay una tarea corriendo, solo la vigila (y la detiene si se quedó pegada).
  2. Si hay clips listos, los sube seguidos (o espaciados, si se elige una separación).
  3. Si ya no quedan clips por subir, arranca el siguiente contenido (uno).

Los clips de campañas pagadas nunca se suben solos: esperan revisión, porque hay
que registrarlos en Content Rewards en menos de 30 minutos.
"""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import threading
from datetime import datetime, timedelta
from pathlib import Path
from typing import Callable

from .config import LOGS_DIR, ROOT, RunLogger, Settings, load_queue, load_streamers, read_progress, save_queue
from . import tiktok
from .horario import DEFAULT_PEAK_HOURS, is_peak_now, next_peak_time
from .publisher import blocked_platforms, load_reparto, publish_clip_item, retry_youtube_pending, youtube_blocked_until, youtube_pending_clips

STATE = LOGS_DIR / "piloto_estado.json"
CADA_SEG = 300
MAX_INTENTOS = 3
PEGADA_MIN = 90
MIN_LIBRE_GB = 20
MAX_POR_REVISAR = 10
DEFAULTS = {
    "activo": False,
    "separacion_min": 0,  # 0 = todos seguidos
    "max_dia": 50,
    "usar_horas_pico": False,
    "horas_pico": list(DEFAULT_PEAK_HOURS),
    "trabajos": [],
    "tarea": None,
    "subidas": [],
    "fallos_seguidos": 0,
    "no_buscar_antes": "",
    "ultima_revision": "",
    "estado": "",
    "historial": [],
}
_LOCK = threading.RLock()
_TICK = threading.Lock()


def load_state() -> dict:
    with _LOCK:
        try:
            data = json.loads(STATE.read_text(encoding="utf-8"))
        except Exception:
            data = {}
        return {**json.loads(json.dumps(DEFAULTS)), **data}


def update_state(**fields) -> dict:
    with _LOCK:
        st = load_state()
        st.update(fields)
        STATE.parent.mkdir(parents=True, exist_ok=True)
        tmp = STATE.with_suffix(".tmp")
        tmp.write_text(json.dumps(st, ensure_ascii=False, indent=2), encoding="utf-8")
        tmp.replace(STATE)
        return st


def _note(msg: str) -> str:
    """Guarda el estado actual; al historial solo van los cambios."""
    now = datetime.now().isoformat(timespec="seconds")
    st = load_state()
    hist = st["historial"]
    if not hist or hist[0].get("msg") != msg:
        hist.insert(0, {"at": now, "msg": msg})
    update_state(estado=msg, ultima_revision=now, historial=hist[:40])
    return msg


def _parse(ts: str) -> datetime | None:
    try:
        return datetime.fromisoformat(ts)
    except (TypeError, ValueError):
        return None


def running_pids() -> list[str]:
    """Tareas del pipeline vivas, aunque las haya lanzado otro panel o la terminal."""
    try:
        out = subprocess.run(["pgrep", "-f", "hoyclips --mode"], capture_output=True, text=True, timeout=10).stdout
        return out.split()
    except Exception:
        return []


def add_job(job: dict) -> dict:
    st = load_state()
    jobs = st["trabajos"]
    key = (job.get("file") or job.get("url"), job.get("campaign"))
    if not any((j.get("file") or j.get("url"), j.get("campaign")) == key for j in jobs):
        jobs.append({**job, "intentos": 0})
    return update_state(trabajos=jobs)


class Piloto:
    def __init__(self, launch: Callable[[dict], str], is_running: Callable[[], bool]):
        self.launch = launch
        self.is_running = is_running
        self._wake = threading.Event()

    def start(self) -> None:
        threading.Thread(target=self._loop, name="piloto", daemon=True).start()

    def wake(self) -> None:
        self._wake.set()

    def _loop(self) -> None:
        self._wake.wait(15)
        while True:
            self._wake.clear()
            if load_state()["activo"]:
                try:
                    self.tick()
                except Exception as exc:
                    _note(f"Error en la revisión: {str(exc)[:200]}")
            self._wake.wait(CADA_SEG)

    def tick(self) -> str:
        if not _TICK.acquire(blocking=False):
            return "Ya hay una revisión en curso."
        try:
            return self._tick()
        finally:
            _TICK.release()

    def _tick(self) -> str:
        now = datetime.now()
        settings = Settings.load()

        # 1. Una tarea corriendo: vigilar y nada más
        pids = running_pids()
        if pids or self.is_running():
            prog = read_progress()
            last = _parse(prog.get("updated_at", ""))
            if pids and last and now - last > timedelta(minutes=PEGADA_MIN):
                subprocess.run(["kill", *pids], timeout=10)
                return _note(f"La tarea llevaba más de {PEGADA_MIN} min sin avanzar; la detuve y la reintento luego.")
            return _note(f"Trabajando: {prog.get('streamer') or 'contenido'} · {prog.get('stage') or 'iniciando'}")

        self._close_job()

        # TikTok por Buffer (tope propio: 15 cada 24 h)
        tk = tiktok.send_pending(RunLogger(LOGS_DIR / "piloto.txt"), int(load_state()["separacion_min"]))
        if tk["enviados"]:
            _note(f"TikTok: {tk['enviados']} clip(s) publicados.")
        elif tk["error"]:
            _note(f"TikTok: {tk['error']}")

        st = load_state()
        queue = load_queue()
        listos = [c for c in queue if c.get("status") == "aprobado" and not c.get("campaign")]
        if os.environ.get("BLOCK_HIGH_COPYRIGHT", "false").strip().lower() in {"1", "true", "yes"}:
            listos = [c for c in listos if (c.get("copyright_check") or {}).get("risk") != "alto"]
        if youtube_blocked_until():
            # Los que solo pueden ir a YouTube esperan a que se levante el límite
            listos = [c for c in listos if not {"facebook", "tiktok"} <= blocked_platforms(c)]
        listos.sort(key=lambda c: (c.get("created_at", ""), c.get("clip_id", "")))

        # 2. Subir los clips listos
        hoy = [s for s in st["subidas"] if (_parse(s) or datetime.min) > now - timedelta(hours=24)]
        ultima = max((_parse(s) for s in hoy), default=None)
        espera = ultima + timedelta(minutes=int(st["separacion_min"])) if ultima else None
        redes = bool(settings.publish_platforms) or tiktok.active()
        pico_ok = True
        pico_hrs = st.get("horas_pico") or DEFAULT_PEAK_HOURS
        if st.get("usar_horas_pico") and not is_peak_now(pico_hrs, now):
            pico_ok = False
        puede_subir = redes and settings.auto_publish and pico_ok and len(hoy) < int(st["max_dia"]) and (not espera or now >= espera)
        if puede_subir and listos:
            seguidos = int(st["separacion_min"]) == 0
            cupo = int(st["max_dia"]) - len(hoy)
            msg = ""
            for clip in listos[:cupo] if seguidos else listos[:1]:
                if not load_state()["activo"]:
                    return _note("Apagado; dejé de subir.")
                msg = self._publish(clip, settings, hoy)
                hoy = load_state()["subidas"]
            tk = tiktok.send_pending(RunLogger(LOGS_DIR / "piloto.txt"), int(load_state()["separacion_min"]))
            if tk["enviados"]:
                msg = _note(f"TikTok: {tk['enviados']} clip(s) publicados.")
            return msg
        if listos:
            if not redes:
                return _note(f"{len(listos)} clip(s) listos, pero no hay ninguna red activa en Conexiones.")
            if not settings.auto_publish:
                return _note(f"{len(listos)} clip(s) aprobados, pero la auto-subida está apagada.")
            if not pico_ok:
                nxt = next_peak_time(pico_hrs, now)
                when = nxt.strftime("%I:%M %p") if nxt.date() == now.date() else nxt.strftime("mañana %I:%M %p")
                return _note(f"{len(listos)} clip(s) en espera de hora pico; próxima ventana a las {when}.")
            if len(hoy) >= int(st["max_dia"]):
                return _note(f"Tope de {st['max_dia']} clips en 24 h alcanzado; quedan {len(listos)} en espera.")
            return _note(f"{len(listos)} clip(s) en espera; el próximo sube a las {espera.strftime('%I:%M %p')}.")
        if puede_subir and youtube_pending_clips() and not youtube_blocked_until():
            n = min(5, int(st["max_dia"]) - len(hoy)) if int(st["separacion_min"]) == 0 else 1
            r = retry_youtube_pending(settings, max_items=n)
            update_state(subidas=hoy + [now.isoformat(timespec="seconds")] * max(1, r["subidos"]))
            if r["subidos"]:
                _note(f"Subí a YouTube {r['subidos']} clip(s) atrasado(s); quedan {r['pendientes']}.")

        # 3. Arrancar el siguiente contenido
        return self._next_job(st, queue, now)

    def _publish(self, clip: dict, settings: Settings, hoy: list[str]) -> str:
        cid = clip["clip_id"]
        update_state(subidas=hoy + [datetime.now().isoformat(timespec="seconds")])
        _note(f"Subiendo: {clip.get('title', cid)[:70]}")
        logger = RunLogger(LOGS_DIR / "piloto.txt")
        try:
            res = publish_clip_item(cid, settings, logger=logger)
            if res.get("status") in {"publicado", "publicado_prueba"}:
                last = {x["platform"]: x.get("ok") for x in res.get("publish_log") or []}
                ok = ", ".join(p for p, good in last.items() if good)
                return _note(f"Subido ({ok}): {clip.get('title', cid)[:70]}")
            err = "ninguna red lo aceptó"
        except Exception as exc:
            err = str(exc)[:160]
        if youtube_blocked_until() and {"facebook", "tiktok"} <= blocked_platforms(clip):
            return _note("YouTube puso un límite de subidas; los clips esperan y se reintentan solos.")
        queue = load_queue()
        for c in queue:
            if c.get("clip_id") == cid and c.get("status") == "aprobado":
                c["piloto_intentos"] = int(c.get("piloto_intentos") or 0) + 1
                if c["piloto_intentos"] >= MAX_INTENTOS:
                    c["status"] = "pendiente_revision"  # deja de insistir y avisa
                    err += " — pasa a Por revisar"
        save_queue(queue)
        return _note(f"No se pudo subir «{clip.get('title', cid)[:50]}»: {err}")

    def _close_job(self) -> None:
        """Mira cómo terminó la última tarea lanzada por el piloto."""
        st = load_state()
        tarea = st["tarea"]
        if not tarea:
            return
        nuevos = [c for c in load_queue() if c.get("created_at", "") >= tarea["inicio"]]
        jobs = st["trabajos"]
        if tarea.get("trabajo"):
            for j in list(jobs):
                if j.get("id") == tarea["trabajo"]:
                    j["intentos"] = int(j.get("intentos") or 0) + 1
                    if nuevos or j["intentos"] >= MAX_INTENTOS:
                        jobs.remove(j)
                    if not nuevos and j["intentos"] >= MAX_INTENTOS:
                        _note(f"Descarté «{j.get('streamer')}» tras {MAX_INTENTOS} intentos sin clips.")
        if nuevos:
            update_state(tarea=None, trabajos=jobs, fallos_seguidos=0, no_buscar_antes="")
            _note(f"Listo: {len(nuevos)} clip(s) nuevos de {nuevos[0].get('streamer_name', '')}.")
            return
        fallos = int(st["fallos_seguidos"]) + 1
        # Sin contenido nuevo o con fallo: espera antes de volver a buscar
        pausa = timedelta(minutes=10 if fallos < 3 else 60)
        update_state(
            tarea=None, trabajos=jobs, fallos_seguidos=fallos,
            no_buscar_antes=(datetime.now() + pausa).isoformat(timespec="seconds"),
        )

    def _next_job(self, st: dict, queue: list[dict], now: datetime) -> str:
        st = load_state()
        antes = _parse(st["no_buscar_antes"])
        if antes and now < antes:
            return _note(f"Sin contenido nuevo; vuelvo a buscar a las {antes.strftime('%I:%M %p')}.")
        libre = shutil.disk_usage(ROOT).free / 1e9
        if libre < MIN_LIBRE_GB:
            return _note(f"Poco espacio en disco ({libre:.0f} GB libres); no descargo más hasta que liberes.")
        jobs = st["trabajos"]
        if jobs:
            job = jobs[0]
            job.setdefault("id", now.strftime("%Y%m%d%H%M%S"))
            body = {k: job[k] for k in ("mode", "file", "url", "streamer", "campaign") if job.get(k)}
            nombre, ref = job.get("streamer") or "Trabajo", job["id"]
        else:
            por_revisar = sum(1 for c in queue if c.get("status") == "pendiente_revision" and not c.get("campaign"))
            if por_revisar >= MAX_POR_REVISAR:
                return _note(f"Hay {por_revisar} clips por revisar; espero antes de crear más.")
            if not any(s.get("enabled") for s in load_streamers()):
                return _note("No hay streamers activos; activa alguno en el panel.")
            body, nombre, ref = {"mode": "auto"}, "el contenido más reciente", ""
        update_state(trabajos=jobs, tarea={"trabajo": ref, "inicio": now.isoformat(timespec="seconds")})
        self.launch({**body, "piloto": True})
        return _note(f"Arranqué: {nombre}.")


def summary() -> dict:
    st = load_state()
    now = datetime.now()
    queue = load_queue()
    hoy = [s for s in st["subidas"] if (_parse(s) or datetime.min) > now - timedelta(hours=24)]
    return {
        "activo": st["activo"],
        "estado": st["estado"],
        "ultima_revision": st["ultima_revision"],
        "separacion_min": st["separacion_min"],
        "max_dia": st["max_dia"],
        "usar_horas_pico": bool(st.get("usar_horas_pico")),
        "horas_pico": list(st.get("horas_pico") or DEFAULT_PEAK_HOURS),
        "subidas_24h": len(hoy),
        "en_espera": sum(1 for c in queue if c.get("status") == "aprobado" and not c.get("campaign")),
        "campana_por_revisar": sum(1 for c in queue if c.get("status") == "pendiente_revision" and c.get("campaign")),
        "trabajos": [j.get("streamer") or j.get("url") or j.get("file") for j in st["trabajos"]],
        "streamers_activos": sum(1 for s in load_streamers() if s.get("enabled")),
        "reparto": load_reparto()["activo"],
        "historial": st["historial"][:12],
    }
