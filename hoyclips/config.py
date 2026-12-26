"""Configuración y utilidades compartidas de Hoy También Clips."""
from __future__ import annotations

import json
import os
import shutil
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CONFIG_DIR = ROOT / "config"
STREAMERS_FILE = CONFIG_DIR / "streamers.json"
LOGS_DIR = ROOT / "logs"
OUTPUT_DIR = ROOT / "output"
DOWNLOADS_DIR = ROOT / "downloads"
CREDENTIALS_DIR = ROOT / "credentials"
PROCESSED_FILE = LOGS_DIR / "procesados.json"
QUEUE_FILE = LOGS_DIR / "cola.json"
PAUSE_FILE = LOGS_DIR / "PAUSA"
PROGRESS_FILE = LOGS_DIR / "progreso.json"
JOBS_DIR = LOGS_DIR / "jobs"


def _active_progress_file() -> Path:
    job_id = os.environ.get("HT_JOB_ID", "").strip()
    if job_id:
        JOBS_DIR.mkdir(parents=True, exist_ok=True)
        return JOBS_DIR / f"{job_id}.json"
    return PROGRESS_FILE


def write_progress(
    *,
    active: bool,
    stage: str,
    percent: float | None = None,
    detail: str = "",
    speed: str = "",
    eta: str = "",
    streamer: str = "",
    reset: bool = False,
) -> None:
    ensure_dirs()
    target = _active_progress_file()
    job_id = os.environ.get("HT_JOB_ID", "").strip()
    prev = {} if reset else _read_json_safe(target)
    stage_percents = dict(prev.get("stage_percents") or {
        "radar": 0.0,
        "descarga": 0.0,
        "momentos": 0.0,
        "editor": 0.0,
        "publicador": 0.0,
    })
    if stage in stage_percents and percent is not None:
        stage_percents[stage] = round(max(0.0, min(100.0, percent)), 1)
    payload = {
        "job_id": job_id,
        "active": active,
        "stage": stage,
        "percent": round(percent, 1) if percent is not None else None,
        "detail": detail,
        "speed": speed,
        "eta": eta,
        "streamer": streamer,
        "stage_percents": stage_percents,
        "updated_at": datetime.now().isoformat(timespec="seconds"),
    }
    tmp = target.with_suffix(".tmp")
    tmp.write_text(json.dumps(payload, ensure_ascii=False), encoding="utf-8")
    tmp.replace(target)
    # También actualiza el archivo legado para compatibilidad CLI
    if target != PROGRESS_FILE:
        tmp_main = PROGRESS_FILE.with_suffix(".tmp")
        tmp_main.write_text(json.dumps(payload, ensure_ascii=False), encoding="utf-8")
        tmp_main.replace(PROGRESS_FILE)


def _read_json_safe(path: Path) -> dict:
    if not path.exists():
        return {}
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError:
        return {}


def read_progress() -> dict:
    empty = {
        "job_id": "",
        "active": False,
        "stage": "",
        "percent": None,
        "detail": "",
        "speed": "",
        "eta": "",
        "streamer": "",
        "stage_percents": {"radar": 0.0, "descarga": 0.0, "momentos": 0.0, "editor": 0.0, "publicador": 0.0},
    }
    data = _read_json_safe(PROGRESS_FILE)
    if not data:
        return empty
    data.setdefault("stage_percents", empty["stage_percents"])
    return data


def ensure_dirs() -> None:
    for d in (CONFIG_DIR, LOGS_DIR, OUTPUT_DIR, DOWNLOADS_DIR, CREDENTIALS_DIR):
        d.mkdir(parents=True, exist_ok=True)


def load_env(path: Path | None = None) -> dict[str, str]:
    env_path = path or (ROOT / ".env")
    values: dict[str, str] = {}
    if not env_path.exists():
        env_path = ROOT / ".env.example"
    if env_path.exists():
        for raw in env_path.read_text(encoding="utf-8", errors="replace").splitlines():
            line = raw.strip()
            if not line or line.startswith("#") or "=" not in line:
                continue
            k, v = line.split("=", 1)
            k = k.strip()
            v = v.strip().strip('"').strip("'")
            values[k] = v
            os.environ.setdefault(k, v)
    return values


def _bool_env(name: str, default: bool) -> bool:
    raw = os.environ.get(name, "").strip().lower()
    if not raw:
        return default
    return raw in {"1", "true", "yes", "si", "sí", "on"}


def _int_env(name: str, default: int) -> int:
    try:
        return int(os.environ.get(name, "").strip() or default)
    except ValueError:
        return default


def find_bin(name: str) -> str | None:
    found = shutil.which(name)
    if found:
        return found
    for candidate in (f"/opt/homebrew/bin/{name}", f"/usr/local/bin/{name}"):
        if Path(candidate).exists():
            return candidate
    return None


def find_whisper_python() -> str | None:
    """Devuelve el ejecutable de Python que tenga faster-whisper instalado."""
    import subprocess
    candidates: list[str] = []
    env_py = os.environ.get("WHISPER_PYTHON", "").strip()
    if env_py:
        candidates.append(env_py)
    candidates.extend([
        str(ROOT / ".venv-voz" / "bin" / "python"),
        str(ROOT.parent / ".venv-voz" / "bin" / "python"),
        str(ROOT / ".venv" / "bin" / "python"),
        str(ROOT.parent / ".venv" / "bin" / "python"),
    ])
    for cand in candidates:
        p = Path(cand)
        if not p.exists():
            continue
        try:
            r = subprocess.run(
                [str(p), "-c", "import faster_whisper"],
                capture_output=True,
                timeout=10,
            )
            if r.returncode == 0:
                return str(p)
        except Exception:
            continue
    return None


@dataclass
class Settings:
    channel_name: str
    channel_handle: str
    port: int
    max_streams_per_run: int
    max_download_minutes: int
    download_max_height: int
    content_language: str
    clips_per_stream: int
    clip_min_seconds: int
    clip_max_seconds: int
    clip_layout: str
    auto_subtitles: bool
    whisper_model: str
    watermark_text: str
    enable_voiceover: bool
    voice_name: str
    enable_outro_cta: bool
    outro_cta_text: str
    llm_backend: str
    claude_code_model: str
    gemini_model: str
    agy_model: str
    publish_platforms: list[str]
    publish_dry_run: bool
    require_approval: bool
    auto_publish: bool
    youtube_privacy: str

    @classmethod
    def load(cls) -> "Settings":
        ensure_dirs()
        load_env()
        platforms = [
            p.strip().lower()
            for p in os.environ.get("PUBLISH_PLATFORMS", "facebook,youtube").split(",")
            if p.strip()
        ]
        yt_privacy = os.environ.get("YOUTUBE_PRIVACY", "public").strip().lower()
        if yt_privacy not in {"public", "unlisted", "private"}:
            yt_privacy = "public"
        layout = os.environ.get("CLIP_LAYOUT", "blur").strip().lower()
        if layout not in {"blur", "crop"}:
            layout = "blur"
        return cls(
            channel_name=os.environ.get("CHANNEL_NAME", "Hoy También").strip(),
            channel_handle=os.environ.get("CHANNEL_HANDLE", "@mi_canal").strip(),
            port=_int_env("HT_PORT", 8770),
            max_streams_per_run=_int_env("MAX_STREAMS_PER_RUN", 2),
            max_download_minutes=_int_env("STREAM_MAX_DOWNLOAD_MINUTES", 45),
            download_max_height=_int_env("DOWNLOAD_MAX_HEIGHT", 720),
            content_language=os.environ.get("CONTENT_LANGUAGE", "es").strip(),
            clips_per_stream=_int_env("CLIPS_PER_STREAM", 5),
            clip_min_seconds=_int_env("CLIP_MIN_SECONDS", 20),
            clip_max_seconds=_int_env("CLIP_MAX_SECONDS", 55),
            clip_layout=layout,
            auto_subtitles=_bool_env("AUTO_SUBTITLES", True),
            whisper_model=os.environ.get("WHISPER_MODEL", "small").strip(),
            watermark_text=os.environ.get("WATERMARK_TEXT", "Hoy También").strip(),
            enable_voiceover=_bool_env("ENABLE_VOICEOVER", True),
            voice_name=os.environ.get("VOICE_NAME", "es-DO-EmilioNeural").strip(),
            enable_outro_cta=_bool_env("ENABLE_OUTRO_CTA", True),
            outro_cta_text=os.environ.get(
                "OUTRO_CTA_TEXT",
                "Si te gustó, dale me gusta y síguenos en Hoy También.",
            ).strip(),
            llm_backend=os.environ.get("LLM_BACKEND", "agy").strip().lower(),
            claude_code_model=os.environ.get("CLAUDE_CODE_MODEL", "sonnet").strip(),
            gemini_model=os.environ.get("GEMINI_MODEL", "gemini-2.5-flash").strip(),
            agy_model=os.environ.get("AGY_MODEL", "gemini-helium-medium").strip(),
            publish_platforms=platforms,
            publish_dry_run=_bool_env("PUBLISH_DRY_RUN", True),
            require_approval=_bool_env("REQUIRE_APPROVAL", True),
            auto_publish=_bool_env("AUTO_PUBLISH", False),
            youtube_privacy=yt_privacy,
        )


def load_streamers() -> list[dict]:
    ensure_dirs()
    if not STREAMERS_FILE.exists():
        return []
    data = json.loads(STREAMERS_FILE.read_text(encoding="utf-8"))
    return list(data.get("streamers", []))


def save_streamers(streamers: list[dict]) -> None:
    ensure_dirs()
    STREAMERS_FILE.write_text(
        json.dumps({"streamers": streamers}, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )


def load_processed() -> dict[str, dict]:
    if not PROCESSED_FILE.exists():
        return {}
    try:
        return json.loads(PROCESSED_FILE.read_text(encoding="utf-8"))
    except json.JSONDecodeError:
        return {}


def save_processed(data: dict[str, dict]) -> None:
    ensure_dirs()
    PROCESSED_FILE.write_text(
        json.dumps(data, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )


def load_queue() -> list[dict]:
    if not QUEUE_FILE.exists():
        return []
    try:
        data = json.loads(QUEUE_FILE.read_text(encoding="utf-8"))
        return data if isinstance(data, list) else data.get("clips", [])
    except json.JSONDecodeError:
        return []


def save_queue(items: list[dict]) -> None:
    ensure_dirs()
    QUEUE_FILE.write_text(
        json.dumps(items, ensure_ascii=False, indent=2) + "\n",
        encoding="utf-8",
    )


class RunLogger:
    """Logger simple compatible con el lector de logs del panel."""

    def __init__(self, log_path: Path):
        self.log_path = log_path
        self.log_path.parent.mkdir(parents=True, exist_ok=True)

    def log(self, who: str, msg: str) -> None:
        stamp = datetime.now().strftime("%H:%M:%S")
        line = f"{stamp} {who:<12} {msg}"
        print(line, flush=True)
        with self.log_path.open("a", encoding="utf-8") as fh:
            fh.write(line + "\n")
