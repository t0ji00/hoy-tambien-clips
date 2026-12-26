"""Calendario y análisis de horas pico para publicación automática."""
from __future__ import annotations

import json
from datetime import datetime, timedelta

from .config import LOGS_DIR, load_queue

DEFAULT_PEAK_HOURS = [12, 13, 18, 19, 20, 21]

SLOTS = [
    ("00–06", "Madrugada", 0, 6),
    ("06–10", "Mañana", 6, 10),
    ("10–14", "Mediodía", 10, 14),
    ("14–18", "Tarde", 14, 18),
    ("18–21", "Noche pico", 18, 21),
    ("21–24", "Noche", 21, 24),
]


def _to_local_dt(raw: str) -> datetime | None:
    if not raw:
        return None
    s = str(raw).strip()
    if s.endswith("+0000"):
        s = s[:-5] + "+00:00"
    try:
        dt = datetime.fromisoformat(s.replace("Z", "+00:00"))
    except ValueError:
        return None
    local_tz = datetime.now().astimezone().tzinfo
    if dt.tzinfo is not None:
        return dt.astimezone(local_tz)
    return dt.replace(tzinfo=local_tz)


def _load_videos_fallback() -> list[dict]:
    cache = LOGS_DIR / "comunidad_cache.json"
    if cache.exists():
        try:
            data = json.loads(cache.read_text(encoding="utf-8"))
            vids = data.get("videos") or []
            if vids:
                return vids
        except Exception:
            pass
    out = []
    for c in load_queue():
        for entry in c.get("publish_log") or []:
            if entry.get("ok") and entry.get("at"):
                out.append({"published_at": entry["at"], "views": 0})
    return out


def is_peak_now(hours: list[int] | None = None, now: datetime | None = None) -> bool:
    hrs = [int(h) for h in (hours or DEFAULT_PEAK_HOURS) if 0 <= int(h) <= 23]
    if not hrs:
        return True
    cur = now or datetime.now()
    return cur.hour in set(hrs)


def next_peak_time(hours: list[int] | None = None, now: datetime | None = None) -> datetime:
    hrs = sorted({int(h) for h in (hours or DEFAULT_PEAK_HOURS) if 0 <= int(h) <= 23})
    cur = now or datetime.now()
    if not hrs:
        return cur
    if cur.hour in hrs:
        return cur
    for h in hrs:
        if h > cur.hour:
            return cur.replace(hour=h, minute=0, second=0, microsecond=0)
    tomorrow = cur + timedelta(days=1)
    return tomorrow.replace(hour=hrs[0], minute=0, second=0, microsecond=0)


def analyze_peak_hours(videos: list[dict] | None = None) -> dict:
    """Agrupa rendimiento por hora y franja, combinando datos reales y referencia."""
    items = videos if videos is not None else _load_videos_fallback()
    by_hour: list[dict] = [{"hour": h, "clips": 0, "views": 0, "avg_views": 0.0} for h in range(24)]

    vids_with_views = 0
    hours_with_views: set[int] = set()
    for v in items:
        dt = _to_local_dt(str(v.get("published_at") or ""))
        if not dt:
            continue
        h = dt.hour
        views = int(v.get("views") or 0)
        by_hour[h]["clips"] += 1
        by_hour[h]["views"] += views
        if views > 0:
            vids_with_views += 1
            hours_with_views.add(h)

    for entry in by_hour:
        c = entry["clips"]
        entry["avg_views"] = round(entry["views"] / c, 1) if c > 0 else 0.0

    slots = []
    for key, label, h0, h1 in SLOTS:
        subset = by_hour[h0:h1]
        clips = sum(x["clips"] for x in subset)
        views = sum(x["views"] for x in subset)
        avg = round(views / clips, 1) if clips > 0 else 0.0
        slots.append({
            "key": key,
            "label": label,
            "start": h0,
            "end": h1,
            "clips": clips,
            "views": views,
            "avg_views": avg,
        })

    if vids_with_views >= 15 and len(hours_with_views) >= 3:
        ranked = sorted(
            [h for h in by_hour if h["clips"] > 0],
            key=lambda x: (x["avg_views"], x["views"], x["clips"]),
            reverse=True,
        )
        best_hours = sorted(x["hour"] for x in ranked[:6])
        source = "datos_reales"
        note = f"Calculado con tus datos reales ({vids_with_views} clips con vistas en {len(hours_with_views)} horas distintas)."
    elif vids_with_views > 0:
        ranked = sorted(
            [h for h in by_hour if h["views"] > 0],
            key=lambda x: (x["avg_views"], x["views"]),
            reverse=True,
        )
        merged = [x["hour"] for x in ranked[:3]]
        for h in DEFAULT_PEAK_HOURS:
            if h not in merged and len(merged) < 6:
                merged.append(h)
        best_hours = sorted(merged)
        source = "mixto"
        note = f"Combinado con tus {vids_with_views} clip(s) con vistas y franjas pico estándar para Reels/Shorts."
    else:
        best_hours = list(DEFAULT_PEAK_HOURS)
        source = "recomendado"
        note = "Usando franjas pico recomendadas para audiencia hispana (se afinará cuando acumules más vistas)."

    now = datetime.now()
    nxt = next_peak_time(best_hours, now)
    return {
        "source": source,
        "best_hours": best_hours,
        "slots": slots,
        "by_hour": by_hour,
        "is_peak_now": is_peak_now(best_hours, now),
        "next_peak": nxt.strftime("%H:%M") if nxt.date() == now.date() else nxt.strftime("mañana %H:%M"),
        "note": note,
    }
