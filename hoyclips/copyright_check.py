"""Detector previo local de posible música con copyright en clips.

Analiza la pista de audio usando ffmpeg (8 kHz mono s16le) y stdlib, sin
APIs externas ni costos. Estima el riesgo en tres niveles:
  - bajo  (< 35)
  - medio (35 - 64)
  - alto  (>= 65)
"""
from __future__ import annotations

import array
import math
import re
import subprocess
from datetime import datetime
from pathlib import Path

from .config import find_bin

_SRT_TIME_RE = re.compile(r"(\d\d):(\d\d):(\d\d)[,.](\d{3})\s*-->\s*(\d\d):(\d\d):(\d\d)[,.](\d{3})")


def _parse_srt_ranges(srt_path: Path | None) -> list[tuple[float, float]]:
    if not srt_path or not srt_path.exists():
        return []
    try:
        raw = srt_path.read_text(encoding="utf-8", errors="replace")
    except Exception:
        return []
    ranges: list[tuple[float, float]] = []
    for m in _SRT_TIME_RE.finditer(raw):
        g = [int(x) for x in m.groups()]
        s = g[0] * 3600 + g[1] * 60 + g[2] + g[3] / 1000.0
        e = g[4] * 3600 + g[5] * 60 + g[6] + g[7] / 1000.0
        if e > s:
            ranges.append((s, e))
    return ranges


def _is_covered(t: float, ranges: list[tuple[float, float]]) -> bool:
    for s, e in ranges:
        if s - 0.15 <= t <= e + 0.15:
            return True
    return False


def analyze_audio_copyright_risk(media_path: Path, srt_path: Path | None = None) -> dict:
    """Evalúa heurísticamente la presencia de música continua o comercial."""
    now = datetime.now().isoformat(timespec="seconds")
    ffmpeg = find_bin("ffmpeg")
    if not ffmpeg or not media_path or not media_path.exists():
        return {
            "risk": "bajo",
            "score": 0,
            "reason": "Sin pista de audio analizable.",
            "metrics": {},
            "checked_at": now,
        }

    sr = 8000
    try:
        proc = subprocess.run(
            [
                ffmpeg, "-v", "error",
                "-i", str(media_path),
                "-t", "90",
                "-vn", "-ac", "1", "-ar", str(sr),
                "-f", "s16le", "-",
            ],
            capture_output=True,
            timeout=30,
        )
    except Exception:
        return {
            "risk": "bajo",
            "score": 0,
            "reason": "No se pudo leer el audio para revisión.",
            "metrics": {},
            "checked_at": now,
        }

    raw = proc.stdout or b""
    usable = len(raw) - (len(raw) % 2)
    if proc.returncode != 0 or usable < sr * 2:
        return {
            "risk": "bajo",
            "score": 0,
            "reason": "Sin pista de audio analizable.",
            "metrics": {},
            "checked_at": now,
        }

    samples = array.array("h")
    samples.frombytes(raw[:usable])
    n = len(samples)
    if n < sr:
        return {
            "risk": "bajo",
            "score": 0,
            "reason": "Audio demasiado corto para evaluar.",
            "metrics": {},
            "checked_at": now,
        }

    # 1) Peak-to-RMS (crest factor)
    peak = max(abs(x) for x in samples) or 1
    sum_sq = 0.0
    for x in samples:
        sum_sq += float(x) * float(x)
    rms_all = math.sqrt(sum_sq / n) or 1.0
    crest_db = round(20.0 * math.log10(peak / rms_all), 2)

    # 2) Envolvente RMS a 10 Hz (ventanas de 0.1 s)
    win = sr // 10
    env: list[float] = []
    silence_thr = 32768.0 * (10.0 ** (-36.0 / 20.0))  # -36 dBFS
    loud_thr = 32768.0 * (10.0 ** (-28.0 / 20.0))     # -28 dBFS
    silent_bins = 0
    for i in range(0, n - win + 1, win):
        acc = 0.0
        for s in samples[i : i + win]:
            acc += float(s) * float(s)
        r = math.sqrt(acc / win)
        env.append(r)
        if r < silence_thr:
            silent_bins += 1

    total_bins = max(1, len(env))
    silence_ratio = round(silent_bins / total_bins, 3)

    # 3) Beat strength: autocorrelación normalizada en lags 4..8 (75-160 BPM aprox.)
    mean_e = sum(env) / total_bins
    centered = [e - mean_e for e in env]
    var = sum(c * c for c in centered)
    beat_strength = 0.0
    if var > 1e-6 and total_bins > 16:
        best_corr = 0.0
        for lag in range(4, 9):
            num = 0.0
            for i in range(total_bins - lag):
                num += centered[i] * centered[i + lag]
            corr = num / var
            if corr > best_corr:
                best_corr = corr
        beat_strength = round(max(0.0, min(1.0, best_corr)), 3)

    # 4) Audio fuerte fuera de subtítulos hablados
    srt_ranges = _parse_srt_ranges(srt_path)
    non_speech_ratio = 0.0
    if srt_ranges:
        loud_bins = 0
        loud_outside = 0
        for i, r in enumerate(env):
            if r >= loud_thr:
                loud_bins += 1
                if not _is_covered(i * 0.1 + 0.05, srt_ranges):
                    loud_outside += 1
        if loud_bins > 0:
            non_speech_ratio = round(loud_outside / loud_bins, 3)

    # Puntaje heurístico (0 - 100)
    score = 0
    reasons: list[str] = []

    if crest_db < 9.5:
        score += 32
        reasons.append(f"audio muy comprimido ({crest_db:.1f} dB)")
    elif crest_db < 11.2:
        score += 20
        reasons.append(f"compresión típica de música ({crest_db:.1f} dB)")
    elif crest_db < 12.8:
        score += 8

    if silence_ratio < 0.03:
        score += 28
        reasons.append("sin pausas de voz")
    elif silence_ratio < 0.08:
        score += 18
        reasons.append("muy pocas pausas de voz")
    elif silence_ratio < 0.12:
        score += 8

    if beat_strength >= 0.48:
        score += 28
        reasons.append(f"ritmo repetitivo marcado ({beat_strength:.2f})")
    elif beat_strength >= 0.30:
        score += 16
        reasons.append(f"posible ritmo de fondo ({beat_strength:.2f})")
    elif beat_strength >= 0.20:
        score += 6

    if srt_ranges:
        if non_speech_ratio >= 0.45:
            score += 22
            reasons.append(f"{int(non_speech_ratio * 100)}% de audio fuerte sin voz")
        elif non_speech_ratio >= 0.28:
            score += 12
            reasons.append(f"{int(non_speech_ratio * 100)}% de audio fuera de diálogo")

    score = max(0, min(100, int(round(score))))
    if score >= 65:
        risk = "alto"
        reason = "Posible música con copyright: " + (", ".join(reasons) or "audio continuo denso.")
    elif score >= 35:
        risk = "medio"
        reason = "Posible música de fondo: " + (", ".join(reasons) or "conviene revisar el audio.")
    else:
        risk = "bajo"
        reason = "Audio predominantemente de voz o pausas naturales."

    return {
        "risk": risk,
        "score": score,
        "reason": reason,
        "metrics": {
            "crest_db": crest_db,
            "silence_ratio": silence_ratio,
            "beat_strength": beat_strength,
            "non_speech_audio_ratio": non_speech_ratio,
        },
        "checked_at": now,
    }
