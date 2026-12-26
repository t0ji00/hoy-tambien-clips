"""Publicación de Facebook Reels exclusiva para la página Hoy También (Meta Graph v27.0).

Nunca imprime ni expone tokens. Lee credenciales EXCLUSIVAMENTE de:
  hoy-tambien-clips/.env  (META_PAGE_ID y META_PAGE_ACCESS_TOKEN)

No usa el respaldo de Trendverso para evitar publicar por error en otra página.
"""
from __future__ import annotations

import json
import os
import subprocess
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

from .config import ROOT, RunLogger, find_bin

GRAPH_VERSION = "v27.0"
GRAPH_BASE = f"https://graph.facebook.com/{GRAPH_VERSION}"


def _parse_env_file(path: Path) -> dict[str, str]:
    data: dict[str, str] = {}
    if not path.exists():
        return data
    for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
        line = raw.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        data[k.strip()] = v.strip().strip('"').strip("'")
    return data


def resolve_facebook_credentials() -> tuple[str, str, str]:
    """Devuelve (page_id, access_token, fuente). fuente: 'local' | 'missing'."""
    local_env = _parse_env_file(ROOT / ".env")
    lp = local_env.get("META_PAGE_ID", "").strip()
    lt = local_env.get("META_PAGE_ACCESS_TOKEN", "").strip()
    if lp and lt:
        return lp, lt, "local"

    return "", "", "missing"


def get_facebook_status() -> dict:
    """Estado seguro de la conexión de Facebook (nunca devuelve secretos)."""
    page_id, token, source = resolve_facebook_credentials()
    return {
        "connected": bool(page_id and token),
        "source": source,
        "page_id_set": bool(page_id),
        "token_set": bool(token),
    }


def _http_json(req: urllib.request.Request, timeout: int = 300) -> dict:
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8") or "{}")
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        try:
            msg = json.loads(body).get("error", {}).get("message", body)
        except Exception:
            msg = body
        raise RuntimeError(f"Meta HTTP {exc.code}: {msg[:400]}") from None


def _get(path: str, token: str, **params) -> dict:
    params["access_token"] = token
    url = f"{GRAPH_BASE}/{path}?{urllib.parse.urlencode(params)}"
    return _http_json(urllib.request.Request(url))


def _post(path: str, token: str, **params) -> dict:
    params["access_token"] = token
    data = urllib.parse.urlencode(params).encode("utf-8")
    return _http_json(urllib.request.Request(f"{GRAPH_BASE}/{path}", data=data, method="POST"))


def _post_multipart(path: str, token: str, field: str, file_path: Path, content_type: str, **params) -> dict:
    boundary = "----hoyclips" + str(int(time.time() * 1000))
    parts: list[bytes] = []
    for k, v in {**params, "access_token": token}.items():
        parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="{k}"\r\n\r\n{v}\r\n'.encode())
    parts.append(
        (
            f'--{boundary}\r\nContent-Disposition: form-data; name="{field}"; '
            f'filename="{file_path.name}"\r\nContent-Type: {content_type}\r\n\r\n'
        ).encode()
    )
    parts.append(file_path.read_bytes())
    parts.append(f"\r\n--{boundary}--\r\n".encode())
    req = urllib.request.Request(
        f"{GRAPH_BASE}/{path}",
        data=b"".join(parts),
        method="POST",
        headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
    )
    return _http_json(req)


def _upload_binary_curl(upload_url: str, token: str, video_path: Path) -> dict:
    """Sube binario con curl (evita que urllib cambie el casing de cabeceras; token por stdin)."""
    size = video_path.stat().st_size
    cfg = f'header = "Authorization: OAuth {token}"\nheader = "offset: 0"\nheader = "file_size: {size}"\n'
    proc = subprocess.run(
        ["curl", "-s", "-K", "-", "-X", "POST", upload_url, "--data-binary", f"@{video_path}"],
        input=cfg,
        capture_output=True,
        text=True,
        timeout=1200,
    )
    try:
        res = json.loads(proc.stdout or "{}")
    except json.JSONDecodeError:
        res = {}
    if not res.get("success") and not res.get("id"):
        raise RuntimeError(f"Subida rechazada por Meta: {(proc.stdout or proc.stderr)[:300]}")
    return res


def _probe_duration(video_path: Path) -> float | None:
    ffprobe = find_bin("ffprobe")
    if not ffprobe:
        return None
    try:
        out = subprocess.run(
            [ffprobe, "-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", str(video_path)],
            capture_output=True,
            text=True,
            timeout=30,
        ).stdout
        return float(out.strip())
    except Exception:
        return None


def publish_facebook_reel(
    video_path: Path,
    cover_path: Path | None,
    description: str,
    logger: RunLogger | None = None,
) -> dict:
    """Publica un clip vertical como Reel en la Página de Facebook conectada."""
    if not video_path.exists():
        raise FileNotFoundError(f"No existe el video: {video_path}")

    page_id, token, source = resolve_facebook_credentials()
    if not page_id or not token:
        raise RuntimeError("No hay credenciales de Facebook configuradas (META_PAGE_ID / META_PAGE_ACCESS_TOKEN).")

    if logger:
        logger.log("publicador", f"Subiendo a Facebook Reels (credenciales: {source})...")

    duration = _probe_duration(video_path)
    if duration and duration > 90:
        # Videos > 90 s van por /videos (igual que Trendverso)
        boundary = "----hoyclips" + str(int(time.time() * 1000))
        parts: list[bytes] = []
        for k, v in {"description": description, "published": "true", "access_token": token}.items():
            parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="{k}"\r\n\r\n{v}\r\n'.encode())
        parts.append(
            (
                f'--{boundary}\r\nContent-Disposition: form-data; name="source"; '
                f'filename="{video_path.name}"\r\nContent-Type: video/mp4\r\n\r\n'
            ).encode()
        )
        parts.append(video_path.read_bytes())
        parts.append(b"\r\n")
        if cover_path and cover_path.exists():
            ctype = "image/jpeg" if cover_path.suffix.lower() in {".jpg", ".jpeg"} else "image/png"
            parts.append(
                (
                    f'--{boundary}\r\nContent-Disposition: form-data; name="thumb"; '
                    f'filename="{cover_path.name}"\r\nContent-Type: {ctype}\r\n\r\n'
                ).encode()
            )
            parts.append(cover_path.read_bytes())
            parts.append(b"\r\n")
        parts.append(f"--{boundary}--\r\n".encode())
        req = urllib.request.Request(
            f"https://graph-video.facebook.com/{GRAPH_VERSION}/{page_id}/videos",
            data=b"".join(parts),
            method="POST",
            headers={"Content-Type": f"multipart/form-data; boundary={boundary}"},
        )
        vid = _http_json(req, timeout=1200)["id"]
        link = f"https://www.facebook.com/{vid}"
        return {"id": vid, "url": link, "source": source}

    # Flujo estándar de Facebook Reels (<= 90 s)
    init = _post(f"{page_id}/video_reels", token, upload_phase="start")
    vid = init["video_id"]
    upload_url = init.get("upload_url") or f"https://rupload.facebook.com/video-upload/{GRAPH_VERSION}/{vid}"
    _upload_binary_curl(upload_url, token, video_path)

    if cover_path and cover_path.exists():
        ctype = "image/jpeg" if cover_path.suffix.lower() in {".jpg", ".jpeg"} else "image/png"
        try:
            _post_multipart(f"{vid}/thumbnails", token, "source", cover_path, ctype, is_preferred="true")
        except Exception:
            pass

    _post(
        f"{page_id}/video_reels",
        token,
        upload_phase="finish",
        video_id=vid,
        video_state="PUBLISHED",
        description=description,
    )

    link = f"https://www.facebook.com/reel/{vid}"
    for _ in range(30):
        time.sleep(6)
        st = _get(vid, token, fields="status,permalink_url")
        phase = (st.get("status") or {}).get("video_status")
        if st.get("permalink_url"):
            link = st["permalink_url"]
            if link.startswith("/"):
                link = "https://www.facebook.com" + link
        if phase in {"ready", "published"}:
            break
        if phase == "error":
            raise RuntimeError(f"Facebook rechazó el reel: {st.get('status')}")

    return {"id": vid, "url": link, "source": source}
