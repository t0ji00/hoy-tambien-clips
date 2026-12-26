"""Publicación de YouTube Shorts exclusiva para el canal Hoy También (YouTube Data API v3).

Nunca imprime ni expone tokens.
Guarda el token OAuth EXCLUSIVAMENTE en:
  hoy-tambien-clips/credentials/youtube_token.json
No reutiliza el token del canal de Trendverso.
"""
from __future__ import annotations

import json
from pathlib import Path

from .config import CREDENTIALS_DIR, ROOT, RunLogger

SCOPES = [
    "https://www.googleapis.com/auth/youtube.upload",
    "https://www.googleapis.com/auth/youtube.readonly",
]
TOKEN_FILE = CREDENTIALS_DIR / "youtube_token.json"
CHANNEL_INFO_FILE = CREDENTIALS_DIR / "youtube_channel.json"


def resolve_client_secret() -> Path | None:
    """Busca youtube_client_secret.json local o en el proyecto padre (solo credencial de app)."""
    local_secret = CREDENTIALS_DIR / "youtube_client_secret.json"
    if local_secret.exists():
        return local_secret
    parent_secret = ROOT.parent / "credentials" / "youtube_client_secret.json"
    if parent_secret.exists():
        return parent_secret
    return None


def get_youtube_status() -> dict:
    """Estado seguro de la conexión de YouTube (nunca devuelve secretos)."""
    channel_name = ""
    channel_id = ""
    if CHANNEL_INFO_FILE.exists():
        try:
            info = json.loads(CHANNEL_INFO_FILE.read_text(encoding="utf-8"))
            channel_name = str(info.get("title") or "").strip()
            channel_id = str(info.get("id") or "").strip()
        except Exception:
            pass
    return {
        "connected": TOKEN_FILE.exists(),
        "client_secret_found": bool(resolve_client_secret()),
        "channel_name": channel_name,
        "channel_id": channel_id,
    }


def _load_credentials(interactive: bool = False):
    from google.auth.transport.requests import Request
    from google.oauth2.credentials import Credentials

    creds = Credentials.from_authorized_user_file(str(TOKEN_FILE), SCOPES) if TOKEN_FILE.exists() else None
    if creds and creds.expired and creds.refresh_token:
        creds.refresh(Request())
        TOKEN_FILE.parent.mkdir(parents=True, exist_ok=True)
        TOKEN_FILE.write_text(creds.to_json(), encoding="utf-8")

    if not creds or not creds.valid:
        if not interactive:
            raise RuntimeError(
                "YouTube no está conectado. Pulsa 'Conectar YouTube' en el panel o ejecuta 'Conectar YouTube.command'."
            )
        from google_auth_oauthlib.flow import InstalledAppFlow

        secret = resolve_client_secret()
        if not secret:
            raise RuntimeError(
                "Falta youtube_client_secret.json en credentials/ (Google Cloud Console → OAuth Desktop app)."
            )
        flow = InstalledAppFlow.from_client_secrets_file(str(secret), SCOPES)
        creds = flow.run_local_server(port=0)
        TOKEN_FILE.parent.mkdir(parents=True, exist_ok=True)
        TOKEN_FILE.write_text(creds.to_json(), encoding="utf-8")

    return creds


def connect_youtube_interactive() -> dict:
    """Abre el navegador para autorizar el canal de YouTube Hoy También y guarda su token."""
    from googleapiclient.discovery import build

    creds = _load_credentials(interactive=True)
    youtube = build("youtube", "v3", credentials=creds)
    resp = youtube.channels().list(part="snippet", mine=True).execute()
    items = resp.get("items") or []
    channel = items[0] if items else {}
    info = {
        "id": str(channel.get("id") or ""),
        "title": str((channel.get("snippet") or {}).get("title") or "YouTube"),
    }
    CHANNEL_INFO_FILE.parent.mkdir(parents=True, exist_ok=True)
    CHANNEL_INFO_FILE.write_text(json.dumps(info, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"✓ Canal de YouTube conectado: {info['title']} ({info['id']})")
    return info


def check_channel() -> str:
    """Comprueba el acceso y devuelve el nombre del canal."""
    from googleapiclient.discovery import build

    items = build("youtube", "v3", credentials=_load_credentials()).channels().list(part="snippet", mine=True).execute().get("items") or []
    if not items:
        raise RuntimeError("La cuenta de Google no tiene un canal de YouTube.")
    return str(items[0]["snippet"].get("title") or "")


def disconnect() -> None:
    TOKEN_FILE.unlink(missing_ok=True)
    CHANNEL_INFO_FILE.unlink(missing_ok=True)


def publish_youtube_short(
    video_path: Path,
    title: str,
    description: str,
    hashtags: list[str],
    privacy: str = "public",
    logger: RunLogger | None = None,
) -> dict:
    """Sube un clip vertical como YouTube Short al canal Hoy También."""
    if not video_path.exists():
        raise FileNotFoundError(f"No existe el video: {video_path}")

    from googleapiclient.discovery import build
    from googleapiclient.http import MediaFileUpload

    creds = _load_credentials(interactive=False)
    youtube = build("youtube", "v3", credentials=creds)

    clean_title = (title or "Clip Hoy También").strip()
    if "#shorts" not in clean_title.lower():
        if len(clean_title) <= 92:
            clean_title = f"{clean_title} #Shorts"
    clean_title = clean_title[:100]

    tags = [str(t).strip().lstrip("#") for t in (hashtags or []) if str(t).strip()][:15]
    if "shorts" not in [t.lower() for t in tags]:
        tags.append("shorts")

    priv = privacy if privacy in {"public", "unlisted", "private"} else "public"
    body = {
        "snippet": {
            "title": clean_title,
            "description": (description or clean_title)[:5000],
            "tags": tags,
            "categoryId": "24",
        },
        "status": {
            "privacyStatus": priv,
            "selfDeclaredMadeForKids": False,
        },
    }

    if logger:
        logger.log("publicador", f"Subiendo a YouTube Shorts (privacidad: {priv})...")

    media = MediaFileUpload(str(video_path), mimetype="video/mp4", chunksize=-1, resumable=True)
    response = youtube.videos().insert(part="snippet,status", body=body, media_body=media).execute()
    vid = str(response["id"])
    return {
        "id": vid,
        "url": f"https://youtube.com/shorts/{vid}",
        "privacy": priv,
    }


if __name__ == "__main__":
    connect_youtube_interactive()
