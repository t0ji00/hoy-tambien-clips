"""Agente 1: Radar de directos y VODs de streamers configurados."""
from __future__ import annotations

import json
import os
import re
import subprocess
from dataclasses import dataclass, asdict
from datetime import datetime, timedelta

from .config import RunLogger, find_bin, load_processed, load_streamers, write_progress


@dataclass
class StreamCandidate:
    id: str
    title: str
    url: str
    streamer_id: str
    streamer_name: str
    handle: str
    platform: str
    duration: float
    view_count: int
    upload_date: str
    tags: list[str]
    is_demo: bool = False
    kind: str = "directo"  # "directo" o "video"

    def to_dict(self) -> dict:
        return asdict(self)


def _fetch_ytdlp_entries(target: str, limit: int = 5) -> list[dict]:
    ytdlp = find_bin("yt-dlp")
    if not ytdlp:
        return []
    cmd = [
        ytdlp,
        "--flat-playlist",
        "--dump-json",
        "--no-warnings",
        "--playlist-end",
        str(limit),
        target,
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
    if proc.returncode != 0:
        return []
    entries: list[dict] = []
    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            entries.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    return entries


def content_sources() -> tuple[set[str], int]:
    """Qué buscar (directos / videos) y antigüedad máxima de los videos, desde el .env."""
    raw = (os.environ.get("CONTENT_SOURCES") or "directos,videos").lower()
    kinds = {k.strip() for k in raw.split(",") if k.strip() in {"directos", "videos"}} or {"directos", "videos"}
    try:
        days = int(os.environ.get("VIDEO_MAX_AGE_DAYS") or 60)
    except ValueError:
        days = 60
    return kinds, max(7, min(365, days))


def _channel_base(url: str) -> str:
    """https://www.youtube.com/@Canal/streams -> https://www.youtube.com/@Canal"""
    return re.sub(r"/(streams|videos|shorts|featured|live)/?$", "", url.strip().rstrip("/"))


def _fetch_upload_date(url: str) -> str:
    """Fecha de subida (YYYYMMDD) de un video; con --flat-playlist muchas veces no viene."""
    ytdlp = find_bin("yt-dlp")
    if not ytdlp:
        return ""
    proc = subprocess.run(
        [ytdlp, "--skip-download", "--no-warnings", "--no-playlist", "--print", "%(upload_date)s", url],
        capture_output=True, text=True, timeout=60,
    )
    out = (proc.stdout or "").strip().splitlines()
    val = out[-1].strip() if out else ""
    return val if re.fullmatch(r"\d{8}", val) else ""


def _entry_to_candidate(entry: dict, streamer: dict) -> StreamCandidate | None:
    vid = str(entry.get("id") or "").strip()
    url = str(entry.get("url") or entry.get("webpage_url") or "").strip()
    if vid and not url.startswith("http"):
        url = f"https://www.youtube.com/watch?v={vid}"
    if not vid or not url:
        return None
    # Ignora directos programados que aún no empiezan o aún en vivo sin VOD listo
    live_status = str(entry.get("live_status") or "").lower()
    if live_status in {"is_upcoming", "is_live", "post_live"}:
        return None
    title = str(entry.get("title") or f"Directo de {streamer['name']}").strip()
    duration = float(entry.get("duration") or 0)
    # Con --flat-playlist los directos futuros suelen traer duration=0
    if duration < 180:
        return None
    views = int(entry.get("view_count") or 0)
    upload_date = str(entry.get("upload_date") or "")
    if not upload_date and entry.get("timestamp"):
        try:
            upload_date = datetime.fromtimestamp(int(entry["timestamp"])).strftime("%Y%m%d")
        except Exception:
            upload_date = ""
    return StreamCandidate(
        id=vid,
        title=title,
        url=url,
        streamer_id=streamer["id"],
        streamer_name=streamer["name"],
        handle=streamer.get("handle", f"@{streamer['id']}"),
        platform=str(entry.get("ie_key") or "youtube").lower(),
        duration=duration,
        view_count=views,
        upload_date=upload_date,
        tags=list(streamer.get("tags", [streamer["id"], "clips"])),
    )


def _fails_file():
    from .config import LOGS_DIR

    return LOGS_DIR / "fuentes_fallidas.json"


def _load_fails() -> dict[str, int]:
    try:
        return json.loads(_fails_file().read_text(encoding="utf-8"))
    except Exception:
        return {}


def failed_ids() -> set[str]:
    """Contenidos que fallaron 3 veces: no se vuelven a intentar."""
    return {k for k, n in _load_fails().items() if n >= 3}


def note_failure(content_id: str) -> None:
    data = _load_fails()
    data[content_id] = data.get(content_id, 0) + 1
    _fails_file().write_text(json.dumps(data, indent=2), encoding="utf-8")


def find_streams(
    logger: RunLogger,
    max_streams: int = 2,
    streamer_filter: str | None = None,
    demo: bool = False,
) -> list[StreamCandidate]:
    """Busca los directos/VODs más recientes que aún no se han procesado."""
    streamers = load_streamers()
    if streamer_filter:
        streamers = [
            s for s in streamers if s["id"].lower() == streamer_filter.lower()
        ]
    else:
        streamers = [s for s in streamers if s.get("enabled", False)]
    streamers.sort(key=lambda s: int(s.get("priority", 99)))

    if demo:
        logger.log("radar", "Modo demo activo: generando directo de prueba.")
        chosen = streamers[0] if streamers else {
            "id": "ishowspeed",
            "name": "IShowSpeed",
            "handle": "@IShowSpeed",
            "tags": ["ishowspeed", "speed", "viral", "clips"],
        }
        return [
            StreamCandidate(
                id=f"demo-{chosen['id']}-{datetime.now().strftime('%Y%m%d%H%M')}",
                title=f"Directo de prueba — {chosen['name']} (Hoy También Clips)",
                url="demo://local",
                streamer_id=chosen["id"],
                streamer_name=chosen["name"],
                handle=chosen.get("handle", f"@{chosen['id']}"),
                platform="demo",
                duration=90.0,
                view_count=125000,
                upload_date=datetime.now().strftime("%Y%m%d"),
                tags=list(chosen.get("tags", ["clips", "hoytambien"])),
                is_demo=True,
            )
        ]

    ytdlp = find_bin("yt-dlp")
    if not ytdlp:
        logger.log(
            "radar",
            "yt-dlp no está instalado. Ejecuta 'Instalar dependencias.command' o usa modo demo.",
        )
        return []

    processed = load_processed()
    processed_ids = set(processed.keys())
    for val in processed.values():
        u = str(val.get("url") or "")
        if "/downloads/" in u:
            parts = u.split("/downloads/", 1)[1].split("/")
            if parts and parts[0]:
                processed_ids.add(parts[0])
                processed_ids.add(parts[0].rsplit("_", 1)[-1])
    processed_ids |= failed_ids()
    if os.environ.get("HT_PILOTO") == "1" and not streamer_filter:
        # Rota: primero el creador que lleva más tiempo sin clips
        last: dict[str, str] = {}
        for val in processed.values():
            n = str(val.get("streamer") or "")
            last[n] = max(last.get(n, ""), str(val.get("processed_at") or ""))
        ultimo = max(last, key=last.get) if last else ""
        # "frecuente": se alterna con los demás en vez de esperar toda la vuelta
        streamers.sort(key=lambda s: (
            not (s.get("frecuente") and s["name"] != ultimo), last.get(s["name"], ""), int(s.get("priority", 99)),
        ))
    candidates: list[StreamCandidate] = []

    total_s = max(1, len(streamers))
    for idx, streamer in enumerate(streamers, 1):
        if len(candidates) >= max_streams:
            break
        pct = round(((idx - 1) / total_s) * 100.0, 1)
        write_progress(
            active=True,
            stage="radar",
            percent=pct,
            detail=f"Buscando directos y videos de {streamer['name']} ({idx}/{total_s})...",
            streamer=streamer["name"],
        )
        kinds, max_age = content_sources()
        cutoff = (datetime.now() - timedelta(days=max_age)).strftime("%Y%m%d")
        que = " y ".join(k for k in ("directos", "videos") if k in kinds)
        logger.log("radar", f"Buscando {que} recientes de {streamer['name']}...")

        # Fuentes: pestaña de directos y pestaña de videos del canal (+ búsqueda como respaldo)
        targets: list[tuple[str, str]] = []
        base = _channel_base(streamer["channel_url"]) if streamer.get("channel_url") else ""
        if base:
            if "directos" in kinds:
                targets.append(("directo", base + "/streams"))
            if "videos" in kinds and streamer.get("include_videos", True):
                targets.append(("video", base + "/videos"))
        if streamer.get("search_query"):
            targets.append(("directo" if "directos" in kinds else "video", f"ytsearch5:{streamer['search_query']}"))

        options: list[StreamCandidate] = []
        for kind, target in targets:
            if target.startswith("ytsearch") and options:
                break  # la búsqueda solo se usa si el canal no dio nada
            filtro = streamer.get("filtro_titulo")
            entries = _fetch_ytdlp_entries(target, limit=30 if filtro else 6)
            if filtro:
                entries = [e for e in entries if re.search(filtro, str(e.get("title") or ""), re.I)]
                # De lo más nuevo, primero lo más visto
                entries.sort(key=lambda e: int(e.get("view_count") or 0), reverse=True)
            for entry in entries:
                cand = _entry_to_candidate(entry, streamer)
                if not cand or cand.id in processed_ids:
                    continue
                if cand.duration and cand.duration < 180:
                    continue  # fuera Shorts y videos muy cortos
                cand.kind = kind
                if kind == "video" or target.startswith("ytsearch"):
                    if not cand.upload_date:
                        cand.upload_date = _fetch_upload_date(cand.url)
                    if not cand.upload_date or cand.upload_date < cutoff:
                        continue  # solo videos del último mes / últimos meses
                options.append(cand)
                break

        if not options and streamer.get("grabar_en_vivo") and base:
            # Sin videos nuevos: graba un tramo del directo que está al aire
            for entry in _fetch_ytdlp_entries(base + "/streams", limit=5):
                if entry.get("live_status") != "is_live" or not re.search(streamer.get("filtro_titulo") or ".", str(entry.get("title") or ""), re.I):
                    continue
                options.append(StreamCandidate(
                    id=f"{entry['id']}-{datetime.now():%m%d%H%M}", title=str(entry["title"]),
                    url=f"https://www.youtube.com/watch?v={entry['id']}", streamer_id=streamer["id"],
                    streamer_name=streamer["name"], handle=streamer.get("handle", ""), platform="youtube",
                    duration=0.0, view_count=0, upload_date=datetime.now().strftime("%Y%m%d"),
                    tags=list(streamer.get("tags", [])), kind="vivo",
                ))
                break

        if options:
            # Elige lo más nuevo entre el último directo y el último video
            options.sort(key=lambda c: c.upload_date or "00000000", reverse=True)
            cand = options[0]
            if not cand.upload_date:
                cand.upload_date = datetime.now().strftime("%Y%m%d")
            candidates.append(cand)
            logger.log(
                "radar",
                f"Encontrado ({cand.kind}, {cand.upload_date}): {cand.streamer_name} — {cand.title[:60]} ({cand.id})",
            )
        else:
            logger.log("radar", f"Sin directos ni videos nuevos (últimos {max_age} días) para {streamer['name']}.")

    return candidates[:max_streams]
