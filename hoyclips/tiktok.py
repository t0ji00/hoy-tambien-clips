"""TikTok a través de Buffer: publica los clips en automático (API GraphQL de Buffer).

La clave vive solo en credentials/buffer.json (permisos 600) y nunca se imprime.
"""
from __future__ import annotations

import base64
import json
import os
import re
import time
import urllib.error
import urllib.request
from datetime import datetime, timedelta
from pathlib import Path

from .config import CREDENTIALS_DIR, RunLogger, load_queue, save_queue

API = "https://api.buffer.com"
UPLOADS = "https://uploads.buffer.com/uploads"
CRED = CREDENTIALS_DIR / "buffer.json"
MAX_DIA = 15        # tope diario de TikTok
MAX_TEXTO = 2200
MAX_HASHTAGS = 5
MAX_BYTES = 100 * 1024 * 1024


class TikTokError(RuntimeError):
    """`cuenta` = el fallo no es culpa del clip (clave, conexión, límite)."""

    def __init__(self, msg: str, cuenta: bool = False):
        super().__init__(msg)
        self.cuenta = cuenta


def _cred() -> dict:
    try:
        return json.loads(CRED.read_text(encoding="utf-8"))
    except Exception:
        return {}


def _save(data: dict) -> None:
    CRED.parent.mkdir(parents=True, exist_ok=True)
    tmp = CRED.with_suffix(".tmp")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        json.dump(data, fh, ensure_ascii=False)
    tmp.replace(CRED)


def _http(url: str, data: bytes, headers: dict, key: str, timeout: int = 60) -> dict:
    req = urllib.request.Request(url, data=data, method="POST", headers={
        "Authorization": f"Bearer {key}", "User-Agent": "HoyTambienClips/1.0", **headers,
    })
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return json.loads(resp.read() or b"{}")
    except urllib.error.HTTPError as exc:
        if exc.code == 401:
            raise TikTokError("Buffer no aceptó la clave. Crea otra y vuelve a pegarla.", True) from None
        if exc.code == 403:
            raise TikTokError("A la clave de Buffer le faltan permisos (necesita publicar y subir archivos).", True) from None
        if exc.code == 429:
            raise TikTokError("Buffer pidió esperar: se llegó al límite de solicitudes.", True) from None
        detalle = ""
        try:
            detalle = str((json.loads(exc.read()).get("errors") or [{}])[0].get("message", ""))[:160]
        except Exception:
            pass
        raise TikTokError(f"Buffer respondió {exc.code}. {detalle}".strip(), exc.code >= 500) from None
    except (urllib.error.URLError, TimeoutError) as exc:
        raise TikTokError(f"Sin conexión con Buffer: {getattr(exc, 'reason', exc)}", True) from None


def _gql(query: str, variables: dict | None = None, key: str = "") -> dict:
    out = _http(API, json.dumps({"query": query, "variables": variables or {}}).encode(),
                {"Content-Type": "application/json"}, key or _cred().get("key", ""))
    if out.get("errors"):
        raise TikTokError("Buffer: " + str(out["errors"][0].get("message", "error"))[:200])
    return out.get("data") or {}


# --- Conexión -----------------------------------------------------------------

def connect(key: str) -> dict:
    """Comprueba la clave, busca la cuenta de TikTok y guarda todo en la Mac."""
    key = key.strip()
    if not key:
        raise TikTokError("Falta la clave de Buffer.")
    orgs = ((_gql("query { account { organizations { id name } } }", key=key).get("account") or {}).get("organizations")) or []
    canales = []
    for org in orgs:
        d = _gql('query($id: OrganizationId!) { channels(input: { organizationId: $id }) { id name service } }', {"id": org["id"]}, key)
        canales += [{**c, "org": org["id"]} for c in d.get("channels") or [] if str(c.get("service", "")).lower() == "tiktok"]
    if not canales:
        raise TikTokError("La clave funciona, pero en Buffer no hay ninguna cuenta de TikTok conectada.")
    # Con varias cuentas de TikTok se usa la que coincide con CHANNEL_HANDLE
    mio = re.sub(r"[^a-z0-9]", "", os.environ.get("CHANNEL_HANDLE", "").lower())
    propios = [c for c in canales if mio and mio in re.sub(r"[^a-z0-9]", "", c["name"].lower())] or (canales if len(canales) == 1 else [])
    if not propios:
        nombres = ", ".join(c["name"] for c in canales)
        raise TikTokError(f"Buffer tiene varias cuentas de TikTok ({nombres}). Pon la tuya en CHANNEL_HANDLE.")
    c = propios[0]
    prev = _cred()
    _save({"key": key, "org": c["org"], "channel": c["id"], "cuenta": c["name"],
           "desde": prev.get("desde") or datetime.now().isoformat(timespec="seconds")})
    return status()


def disconnect() -> None:
    _save({})


def connected() -> bool:
    return bool(_cred().get("channel"))


def active() -> bool:
    return connected() and not _cred().get("pausado")


def set_active(on: bool) -> None:
    cred = _cred()
    if on and cred.get("pausado"):
        cred["desde"] = datetime.now().isoformat(timespec="seconds")  # no recupera lo de la pausa
    cred["pausado"] = not on
    _save(cred)


def check() -> str:
    """Comprueba que la clave sirve y que la cuenta sigue conectada en Buffer."""
    cred = _cred()
    d = _gql("query($id: OrganizationId!) { channels(input: { organizationId: $id }) { id name service } }", {"id": cred["org"]})
    canal = next((c for c in d.get("channels") or [] if c["id"] == cred["channel"]), None)
    if not canal:
        raise TikTokError("La cuenta de TikTok ya no está conectada en Buffer.", True)
    return canal["name"]


def _logs(clip: dict) -> list[dict]:
    return [l for l in clip.get("publish_log") or [] if l.get("platform") == "tiktok"]


def _hoy(queue: list[dict]) -> int:
    cut = (datetime.now() - timedelta(hours=24)).isoformat(timespec="seconds")
    return sum(1 for c in queue for l in _logs(c) if l.get("ok") and l.get("at", "") > cut)


def status() -> dict:
    q = load_queue()
    return {"conectado": connected(), "cuenta": _cred().get("cuenta", ""), "hoy": _hoy(q), "max": MAX_DIA,
            "pendientes": len(pending_clips(q)) if connected() else 0}


# --- Publicación ----------------------------------------------------------------

def caption(clip: dict) -> str:
    """Texto + hashtags, con un máximo de 5 hashtags (los primeros son los obligatorios)."""
    text = str(clip.get("description") or clip.get("title") or "").strip()
    orden: list[str] = []
    for tag in re.findall(r"#\w+", text) + [str(h) for h in clip.get("hashtags") or []]:
        tag = tag if tag.startswith("#") else f"#{tag}"
        if tag.lower() not in [t.lower() for t in orden] and tag.lower() != "#shorts":
            orden.append(tag)
    req = [h.lower() for h in (clip.get("campaign") or {}).get("hashtags") or []]
    extra = re.findall(r"#\w+", str((clip.get("campaign") or {}).get("caption_extra") or ""))
    req += [h.lower() for h in extra]
    orden.sort(key=lambda t: t.lower() not in req)
    tags = " ".join(orden[:MAX_HASHTAGS])
    cuerpo = re.sub(r"[ \t]+", " ", re.sub(r"#\w+", "", text)).strip()
    return f"{cuerpo[:MAX_TEXTO - len(tags) - 2]}\n{tags}".strip()


def publish(video: Path, clip: dict) -> dict:
    """Sube el video a Buffer y lo publica ya en TikTok. Espera a que Buffer confirme."""
    cred = _cred()
    if not cred.get("channel"):
        raise TikTokError("TikTok no está conectado.", True)
    if _hoy(load_queue()) >= MAX_DIA:
        raise TikTokError(f"Tope de {MAX_DIA} videos de TikTok en 24 h.", True)
    if video.stat().st_size > MAX_BYTES:
        raise TikTokError("El video pasa de 100 MB.")
    b64 = lambda s: base64.b64encode(s.encode()).decode()  # noqa: E731
    asset = _http(UPLOADS, video.read_bytes(), {
        "Tus-Resumable": "1.0.0", "Content-Type": "application/offset+octet-stream",
        "Upload-Metadata": f"filename {b64(video.name)},organizationId {b64(cred['org'])}",
        "Upload-Length": str(video.stat().st_size),
    }, cred["key"], timeout=600)
    if not asset.get("id"):
        raise TikTokError("Buffer no guardó el video.")
    entrada = {
        "channelId": cred["channel"], "text": caption(clip), "schedulingType": "automatic", "mode": "shareNow",
        "assets": [{"video": {"id": asset["id"], "metadata": {"thumbnailOffset": 1500}}}],
    }
    if clip.get("campaign"):
        # Clip pagado: TikTok y la FTC piden declararlo como colaboración
        entrada["metadata"] = {"tiktok": {"isBrandedContent": True}}
    res = _gql("""mutation($input: CreatePostInput!) { createPost(input: $input) {
        ... on PostActionSuccess { post { id } } ... on MutationError { message } } }""", {"input": entrada})["createPost"]
    pid = (res.get("post") or {}).get("id")
    if not pid:
        raise TikTokError(f"Buffer no aceptó la publicación: {res.get('message', 'sin detalle')}")
    # Desde aquí el post existe: nunca se reintenta, para no duplicarlo
    out = {"id": pid, "url": "", "estado": "enviado"}
    for _ in range(18):
        time.sleep(5)
        try:
            p = _gql("query($id: PostId!) { post(input: { id: $id }) { status externalLink error { message } } }", {"id": pid})["post"]
        except (TikTokError, KeyError, TypeError):
            continue
        if p.get("status") == "error":
            raise TikTokError(f"TikTok rechazó el video: {(p.get('error') or {}).get('message', 'sin detalle')}")
        if p.get("status") == "sent":
            return {**out, "url": p.get("externalLink") or "", "estado": "publicado"}
    return out


def pending_clips(queue: list[dict] | None = None) -> list[dict]:
    """Clips normales ya publicados desde que se conectó TikTok y que aún no están ahí."""
    from .publisher import blocked_platforms

    desde = _cred().get("desde", "9")
    out = [
        c for c in (queue if queue is not None else load_queue())
        if not c.get("campaign") and c.get("status") == "publicado" and c.get("created_at", "") >= desde
        and not any(l.get("ok") for l in _logs(c)) and sum(1 for l in _logs(c) if l.get("mode") == "error") < 2 and Path(c.get("video_path", "")).is_file()
        and "tiktok" not in blocked_platforms(c)
    ]
    out.sort(key=lambda c: -float(c.get("score") or 0))
    return out


def send_pending(logger: RunLogger | None = None, separacion_min: int = 0) -> dict:
    """Publica en TikTok los clips normales que falten (con separación, de uno en uno). Nunca lanza: devuelve el resumen."""
    enviados, error = 0, ""
    if not active():
        return {"enviados": 0, "error": ""}
    queue = load_queue()
    libres = max(0, MAX_DIA - _hoy(queue))
    if separacion_min > 0:
        corte = (datetime.now() - timedelta(minutes=separacion_min)).isoformat(timespec="seconds")
        reciente = any(l.get("ok") and l.get("at", "") > corte for c in queue for l in _logs(c))
        libres = 0 if reciente else min(1, libres)
    for clip in pending_clips(queue)[:libres]:
        entry = {"platform": "tiktok", "mode": "live", "ok": True}
        try:
            entry.update(publish(Path(clip["video_path"]), clip))
            enviados += 1
        except Exception as exc:
            error = str(exc)[:200]
            if logger:
                logger.log("error", f"TikTok {clip['clip_id']}: {error}")
            if getattr(exc, "cuenta", False):
                break  # problema de la cuenta: no cuenta contra el clip
            entry.update(mode="error", ok=False, error=error)
        entry["at"] = datetime.now().isoformat(timespec="seconds")
        fresh = load_queue()
        for c in fresh:
            if c.get("clip_id") == clip["clip_id"]:
                c.setdefault("publish_log", []).append(entry)
        save_queue(fresh)
        if entry["ok"] and logger:
            logger.log("publicador", f"✓ TikTok: {clip['clip_id']} {entry.get('url', '')}")
    return {"enviados": enviados, "error": error}
