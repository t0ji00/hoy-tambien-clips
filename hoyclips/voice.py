"""Voz en off automática de intro: ElevenLabs (prioridad) con respaldo gratis Edge TTS.

Nunca imprime ni expone claves de API.
"""
from __future__ import annotations

import asyncio
import json
import os
import urllib.error
import urllib.request
from pathlib import Path

from .config import ROOT, RunLogger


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


def _resolve_elevenlabs() -> tuple[str, str, str]:
    """Devuelve (api_key, voice_id, model_id) desde hoy-tambien-clips/.env o respaldo ../.env."""
    local = _parse_env_file(ROOT / ".env")
    parent = _parse_env_file(ROOT.parent / ".env")

    api_key = (
        os.environ.get("ELEVENLABS_API_KEY")
        or local.get("ELEVENLABS_API_KEY")
        or parent.get("ELEVENLABS_API_KEY")
        or ""
    ).strip()
    voice_id = (
        os.environ.get("ELEVENLABS_NARRATOR_VOICE_ID")
        or local.get("ELEVENLABS_NARRATOR_VOICE_ID")
        or parent.get("ELEVENLABS_NARRATOR_VOICE_ID")
        or ""
    ).strip()
    model_id = (
        os.environ.get("ELEVENLABS_MODEL")
        or local.get("ELEVENLABS_MODEL")
        or parent.get("ELEVENLABS_MODEL")
        or "eleven_multilingual_v2"
    ).strip()
    return api_key, voice_id, model_id


def _synthesize_elevenlabs(text: str, out_mp3: Path, logger: RunLogger | None = None) -> bool:
    api_key, voice_id, model_id = _resolve_elevenlabs()
    if not api_key or not voice_id:
        return False

    url = f"https://api.elevenlabs.io/v1/text-to-speech/{voice_id}"
    payload = {
        "text": text,
        "model_id": model_id,
        "voice_settings": {"stability": 0.45, "similarity_boost": 0.78},
    }
    req = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        method="POST",
        headers={
            "xi-api-key": api_key,
            "Content-Type": "application/json",
            "Accept": "audio/mpeg",
        },
    )
    try:
        with urllib.request.urlopen(req, timeout=60) as resp:
            audio = resp.read()
        out_mp3.parent.mkdir(parents=True, exist_ok=True)
        out_mp3.write_bytes(audio)
        return out_mp3.exists() and out_mp3.stat().st_size > 1024
    except urllib.error.HTTPError as exc:
        if logger:
            logger.log("editor", f"ElevenLabs HTTP {exc.code}; uso respaldo Edge TTS.")
        return False
    except Exception as exc:
        if logger:
            logger.log("editor", f"ElevenLabs omitido ({exc}); uso respaldo Edge TTS.")
        return False


def _synthesize_edge(text: str, out_mp3: Path, voice: str, logger: RunLogger | None = None) -> bool:
    try:
        import edge_tts
    except ImportError:
        if logger:
            logger.log("editor", "edge-tts no disponible en este Python; clip se exporta sin voz en off.")
        return False

    async def _run() -> None:
        comm = edge_tts.Communicate(text, voice=voice, rate="+8%")
        await comm.save(str(out_mp3))

    try:
        out_mp3.parent.mkdir(parents=True, exist_ok=True)
        asyncio.run(_run())
        return out_mp3.exists() and out_mp3.stat().st_size > 1024
    except Exception as exc:
        if logger:
            logger.log("editor", f"Voz en off omitida: {exc}")
        return False


def synthesize_voiceover(
    text: str,
    out_mp3: Path,
    voice: str = "es-DO-EmilioNeural",
    logger: RunLogger | None = None,
) -> bool:
    """Genera un MP3 de narración corta usando ElevenLabs (por defecto) o Edge TTS."""
    clean = (text or "").strip()
    if not clean:
        return False

    local = _parse_env_file(ROOT / ".env")
    provider = (os.environ.get("VOICE_PROVIDER") or local.get("VOICE_PROVIDER") or "elevenlabs").strip().lower()

    if provider == "elevenlabs":
        if _synthesize_elevenlabs(clean, out_mp3, logger=logger):
            return True
    return _synthesize_edge(clean, out_mp3, voice=voice, logger=logger)
