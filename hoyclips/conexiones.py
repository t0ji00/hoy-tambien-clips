"""Conexiones: estado, prueba, pausa y desconexión de cada red donde se publican los clips."""
from __future__ import annotations

import json
from datetime import datetime, timedelta

from . import facebook, tiktok, youtube
from .config import LOGS_DIR, Settings, load_queue
from .publisher import youtube_blocked_until

STATE = LOGS_DIR / "conexiones.json"
REDES = ("facebook", "youtube", "tiktok")
NOMBRES = {"facebook": "Facebook", "youtube": "YouTube", "tiktok": "TikTok"}


def _load() -> dict:
    try:
        return json.loads(STATE.read_text(encoding="utf-8"))
    except Exception:
        return {}


def _save(red: str, **fields) -> None:
    data = _load()
    data.setdefault(red, {}).update(fields)
    STATE.parent.mkdir(parents=True, exist_ok=True)
    tmp = STATE.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
    tmp.replace(STATE)


def connected(red: str) -> bool:
    if red == "facebook":
        return bool(facebook.get_facebook_status()["connected"])
    if red == "youtube":
        return bool(youtube.get_youtube_status()["connected"])
    return tiktok.connected()


def check(red: str) -> dict:
    """Pregunta a la red si el acceso sigue funcionando. Guarda el nombre de la cuenta o el fallo."""
    now = datetime.now().isoformat(timespec="seconds")
    if not connected(red):
        _save(red, error="", cuenta="", comprobado="")
        return {"ok": False, "error": f"{NOMBRES[red]} no está conectado."}
    try:
        if red == "facebook":
            page, token, _ = facebook.resolve_facebook_credentials()
            cuenta = str(facebook._get(page, token, fields="name").get("name") or "")
        elif red == "youtube":
            cuenta = youtube.check_channel()
        else:
            cuenta = tiktok.check()
    except Exception as exc:
        msg = str(exc)[:220] or "No respondió."
        _save(red, error=msg, comprobado=now)
        return {"ok": False, "error": msg}
    _save(red, error="", cuenta=cuenta, comprobado=now)
    return {"ok": True, "cuenta": cuenta}


def active(red: str) -> bool:
    if red == "tiktok":
        return tiktok.active()
    return red in (Settings.load().publish_platforms or [])


def summary() -> list[dict]:
    saved, queue, blocked = _load(), load_queue(), youtube_blocked_until()
    cut = (datetime.now() - timedelta(hours=24)).isoformat(timespec="seconds")
    out = []
    for red in REDES:
        info = saved.get(red) or {}
        logs = [(l.get("at", ""), l, c) for c in queue for l in c.get("publish_log") or [] if l.get("platform") == red]
        logs.sort(key=lambda x: x[0], reverse=True)
        ok = next((x for x in logs if x[1].get("ok") and x[1].get("mode") == "live"), None)
        fallo = logs[0] if logs and not logs[0][1].get("ok") else None
        con = connected(red)
        cuenta = info.get("cuenta") or ""
        if red == "youtube":
            cuenta = cuenta or youtube.get_youtube_status()["channel_name"]
        elif red == "tiktok":
            cuenta = cuenta or tiktok.status()["cuenta"]
        aviso = info.get("error") or ""
        if red == "youtube" and blocked:
            aviso = f"YouTube puso un límite de subidas; se reintenta después de las {blocked.strftime('%I:%M %p del %d/%m')}."
        elif con and not aviso and fallo:
            aviso = f"La última subida falló: {str(fallo[1].get('error') or 'sin detalle')[:180]}"
        out.append({
            "id": red, "nombre": NOMBRES[red], "conectado": con, "activo": con and active(red),
            "cuenta": cuenta if con else "", "aviso": aviso if con else "", "comprobado": info.get("comprobado") or "",
            "hoy": sum(1 for at, l, _ in logs if l.get("ok") and at > cut),
            "max": tiktok.MAX_DIA if red == "tiktok" else 0,
            "ultima": {"at": ok[0], "titulo": ok[2].get("title", ""), "url": ok[1].get("url", "")} if ok else None,
        })
    return out
