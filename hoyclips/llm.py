"""Llamadas a Claude Code o Gemini con salida JSON validada."""
from __future__ import annotations

import json
import os
import subprocess
import tempfile
import urllib.error
import urllib.request
from typing import Any

from .config import Settings, find_bin


def claude_available() -> bool:
    return bool(find_bin("claude"))


def find_agy() -> str | None:
    found = find_bin("agy")
    if found:
        return found
    for candidate in (os.path.expanduser("~/.local/bin/agy"),):
        if os.path.exists(candidate):
            return candidate
    return None


def agy_available() -> bool:
    return bool(find_agy())


def ask_agy_json(
    settings: Settings,
    *,
    system: str,
    prompt: str,
    schema: dict[str, Any],
    timeout: int = 180,
) -> dict[str, Any]:
    """Ejecuta `agy` (Antigravity CLI, sin API key) con salida JSON validada."""
    exe = find_agy()
    if not exe:
        raise RuntimeError("No se encontró el comando `agy` (Antigravity CLI).")

    full_prompt = f"{system}\n\n{prompt}"
    cmd = [
        exe,
        "--no-server",
        "--disable-slash-commands",
        "--model", settings.agy_model or "gemini-helium-medium",
        "--output-format", "json",
        "--json-schema", json.dumps(schema),
        "--print-timeout", f"{timeout}s",
        f"-p={full_prompt}",
    ]
    with tempfile.TemporaryDirectory() as workdir:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            cwd=workdir,
            timeout=timeout + 30,
        )

    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        detail = (proc.stderr or proc.stdout).strip()[-400:]
        raise RuntimeError(f"Respuesta inesperada de agy: {detail}") from exc

    if data.get("status") != "SUCCESS" or data.get("structured_output") is None:
        detail = str(data.get("response") or data.get("error") or proc.stderr)[:400]
        raise RuntimeError(f"agy devolvió un error: {detail}")
    return data["structured_output"]


def get_gemini_api_key() -> str:
    return (os.environ.get("GEMINI_API_KEY") or os.environ.get("GOOGLE_API_KEY") or "").strip()


def gemini_available() -> bool:
    return bool(get_gemini_api_key())


def ask_gemini_json(
    settings: Settings,
    *,
    system: str,
    prompt: str,
    timeout: int = 120,
) -> dict[str, Any]:
    """Llama a la API REST de Google Gemini solicitando respuesta JSON."""
    api_key = get_gemini_api_key()
    if not api_key:
        raise RuntimeError("Falta GEMINI_API_KEY en hoy-tambien-clips/.env.")

    model = settings.gemini_model or "gemini-2.5-flash"
    url = f"https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={api_key}"
    body = {
        "systemInstruction": {"parts": [{"text": system}]},
        "contents": [{"role": "user", "parts": [{"text": prompt}]}],
        "generationConfig": {
            "responseMimeType": "application/json",
            "temperature": 0.4,
        },
    }
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode("utf-8"),
        method="POST",
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            payload = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"Gemini HTTP {exc.code}: {raw[:300]}") from None

    candidates = payload.get("candidates") or []
    if not candidates:
        raise RuntimeError("Gemini no devolvió candidatos.")
    parts = ((candidates[0].get("content") or {}).get("parts")) or []
    text = "".join(p.get("text", "") for p in parts).strip()
    if not text:
        raise RuntimeError("Gemini devolvió una respuesta vacía.")
    return json.loads(text)


def ask_claude_json(
    settings: Settings,
    *,
    system: str,
    prompt: str,
    schema: dict[str, Any],
    effort: str = "medium",
    timeout: int = 180,
) -> dict[str, Any]:
    """Ejecuta `claude -p` y devuelve el dict `structured_output`."""
    exe = find_bin("claude")
    if not exe:
        raise RuntimeError("No se encontró el comando `claude` (Claude Code).")

    cmd = [
        exe, "-p",
        "--output-format", "json",
        "--json-schema", json.dumps(schema),
        "--system-prompt", system,
        "--model", settings.claude_code_model,
        "--effort", effort,
        "--tools", "",
        "--strict-mcp-config",
        "--no-session-persistence",
    ]
    with tempfile.TemporaryDirectory() as workdir:
        proc = subprocess.run(
            cmd,
            input=prompt,
            capture_output=True,
            text=True,
            cwd=workdir,
            timeout=timeout,
        )

    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        detail = (proc.stderr or proc.stdout).strip()[-400:]
        raise RuntimeError(f"Respuesta inesperada de Claude Code: {detail}") from exc

    if data.get("is_error") or data.get("structured_output") is None:
        result = str(data.get("result", ""))
        raise RuntimeError(f"Claude Code error: {result[:400]}")
    return data["structured_output"]
