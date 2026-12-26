"""Agente 3: Detección de momentos virales (picos de audio + subtítulos opcionales)."""
from __future__ import annotations

import array
import json
import math
import re
import subprocess
import tempfile
from dataclasses import dataclass, asdict
from pathlib import Path

from .config import LOGS_DIR, ROOT, RunLogger, Settings, find_bin, find_whisper_python, write_progress
from .llm import agy_available, ask_agy_json, ask_claude_json, ask_gemini_json, claude_available, gemini_available

HOOK_STYLES = ("pregunta", "polemica", "reaccion", "dato_impacto", "intriga")
HOOK_STYLE_LABELS = {
    "pregunta": "Pregunta",
    "polemica": "Polémica",
    "reaccion": "Reacción",
    "dato_impacto": "Dato / Impacto",
    "intriga": "Intriga",
}


def classify_hook_style(title: str) -> str:
    """Clasifica un titular en uno de los 5 estilos de gancho para pruebas A/B."""
    low = (title or "").strip().lower()
    if "?" in low or "¿" in low or re.search(r"^(por qué|porque|cómo|como|qué|que|quién|quien|cuál|cual)\b", low):
        return "pregunta"
    if re.search(r"\b(polémic|polemic|tenso|pelea|discus|critica|se fue contra|le dijo|explot|fuerte|sin filtro|humill|trol|beef)\b", low):
        return "polemica"
    if re.search(r"\b(reacci[oó]n|no pudo creer|qued[oó] en shock|cara de|mira c[oó]mo|no lo creyeron|enloqueci|se rio|llor[oó])\b", low):
        return "reaccion"
    if re.search(r"(\d+\s*(seg|min|mil|m|k|%|d[oó]lares|euros|años|veces)|r[eé]cord|millones|primera vez|nunca antes)", low):
        return "dato_impacto"
    return "intriga"


def _default_debate_question(style: str, streamer_name: str) -> str:
    questions = {
        "pregunta": f"¿Tú qué habrías hecho en el lugar de {streamer_name}?",
        "polemica": "¿Quién tuvo la razón aquí? Te leo en los comentarios.",
        "reaccion": "¿Exageró o era la única reacción posible?",
        "dato_impacto": "¿Te esperabas esa cifra o te sorprendió?",
        "intriga": "¿Qué opinas de cómo terminó este momento?",
    }
    return questions.get(style, "¿Qué opinas de lo que pasó aquí? Te leo abajo.")


@dataclass
class ClipCandidate:
    index: int
    start: float
    end: float
    duration: float
    score: float
    peak_second: float
    title: str
    description: str
    hashtags: list[str]
    transcript: str = ""
    intro_voice: str = ""
    hook_style: str = "intriga"
    debate_question: str = ""

    def to_dict(self) -> dict:
        return asdict(self)


def probe_duration(video_path: Path) -> float:
    ffprobe = find_bin("ffprobe")
    if not ffprobe:
        return 0.0
    cmd = [
        ffprobe,
        "-v", "error",
        "-show_entries", "format=duration",
        "-of", "default=noprint_wrappers=1:nokey=1",
        str(video_path),
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
    if proc.returncode != 0:
        return 0.0
    try:
        return float(proc.stdout.strip())
    except ValueError:
        return 0.0


def compute_energy_profile(video_path: Path, sample_rate: int = 8000) -> list[float]:
    """Calcula la energía RMS por segundo usando ffmpeg y stdlib (sin numpy)."""
    ffmpeg = find_bin("ffmpeg")
    if not ffmpeg:
        return []
    cmd = [
        ffmpeg,
        "-v", "error",
        "-i", str(video_path),
        "-vn",
        "-ac", "1",
        "-ar", str(sample_rate),
        "-f", "s16le",
        "-",
    ]
    proc = subprocess.run(cmd, capture_output=True, timeout=300)
    if proc.returncode != 0 or not proc.stdout:
        return []
    raw = proc.stdout
    usable = len(raw) - (len(raw) % 2)
    samples = array.array("h")
    samples.frombytes(raw[:usable])
    energies: list[float] = []
    step = sample_rate
    for i in range(0, len(samples), step):
        chunk = samples[i : i + step]
        if not chunk:
            continue
        acc = 0.0
        for s in chunk:
            acc += float(s) * float(s)
        rms = math.sqrt(acc / len(chunk)) / 32768.0
        energies.append(rms)
    return energies


def _build_copy(streamer_name: str, handle: str, tags: list[str], idx: int, score: float) -> tuple[str, str, list[str]]:
    hooks = [
        f"Este momento de {streamer_name} se salió de control",
        f"{streamer_name} no pudo creer lo que pasó en directo",
        f"El clip más viral de {streamer_name} hoy",
        f"La reacción de {streamer_name} lo dice todo",
        f"Mira cómo reaccionó {streamer_name} en pleno stream",
    ]
    title = hooks[(idx - 1) % len(hooks)]
    base_tags = ["hoytambien", "clips", "directo", "viral", "reels", "shorts"]
    for t in tags:
        clean = t.lower().lstrip("#").replace(" ", "")
        if clean and clean not in base_tags:
            base_tags.append(clean)
    hashtags = [f"#{t}" for t in base_tags[:8]]
    description = (
        f"{title}.\n\n"
        f"Créditos: {streamer_name} ({handle})\n"
        f"Puntaje viral detectado: {score:.1f}/10\n\n"
        + " ".join(hashtags)
    )
    return title, description, hashtags


def transcribe_with_faster_whisper(
    media_path: Path,
    settings: Settings,
    logger: RunLogger,
    srt_path: Path | None = None,
    lang: str = "",
    timeout: int = 300,
) -> list[dict]:
    """Transcribe usando faster-whisper (vía whisper_helper.py en .venv-voz)."""
    wpy = find_whisper_python()
    if not wpy:
        return []
    helper = ROOT / "hoyclips" / "whisper_helper.py"
    with tempfile.TemporaryDirectory() as td:
        out_json = Path(td) / "transcript.json"
        cmd = [wpy, str(helper), str(media_path), str(out_json), "--model", settings.whisper_model]
        if srt_path is not None:
            cmd.extend(["--srt", str(srt_path)])
        if lang:
            cmd.extend(["--lang", lang])
        try:
            proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            logger.log("momentos", f"faster-whisper excedió {timeout} s; omito este tramo.")
            return []
        if proc.returncode != 0 or not out_json.exists():
            logger.log("momentos", f"faster-whisper omitido: {(proc.stderr or '')[-180:]}")
            return []
        try:
            data = json.loads(out_json.read_text(encoding="utf-8"))
            return list(data.get("segments", []))
        except json.JSONDecodeError:
            return []


def _transcribe_top_windows(
    video_path: Path,
    peak_secs: list[tuple[int, float]],
    duration: float,
    settings: Settings,
    logger: RunLogger,
    streamer_name: str = "",
    max_windows: int = 8,
    window_len: float = 55.0,
    exclude_ranges: list[tuple[float, float]] | None = None,
) -> list[dict]:
    """Para videos largos (> 12 min), transcribe solo las ventanas con mayor energía de audio."""
    ffmpeg = find_bin("ffmpeg")
    if not ffmpeg or not peak_secs:
        return []

    excluded = list(exclude_ranges or [])
    chosen: list[tuple[float, float]] = []
    for sec, _ in peak_secs:
        if len(chosen) >= max_windows:
            break
        start = max(0.0, float(sec) - window_len * 0.4)
        end = min(duration, start + window_len)
        if any(not (end <= s + 5 or start >= e - 5) for s, e in chosen):
            continue
        if any(not (end <= s + 3 or start >= e - 3) for s, e in excluded):
            continue
        chosen.append((start, end))
    chosen.sort(key=lambda w: w[0])

    all_segments: list[dict] = []
    total = max(1, len(chosen))
    with tempfile.TemporaryDirectory() as td:
        for i, (start, end) in enumerate(chosen, 1):
            pct = 40.0 + (i / total) * 30.0
            write_progress(
                active=True,
                stage="momentos",
                percent=round(pct, 1),
                detail=f"Transcribiendo momento {i}/{total} ({settings.whisper_model})...",
                streamer=streamer_name,
            )
            wav_chunk = Path(td) / f"win_{i}.wav"
            cut = subprocess.run(
                [
                    ffmpeg, "-v", "error", "-y",
                    "-ss", f"{start:.2f}",
                    "-i", str(video_path),
                    "-t", f"{end - start:.2f}",
                    "-vn", "-ac", "1", "-ar", "16000",
                    str(wav_chunk),
                ],
                capture_output=True,
                timeout=60,
            )
            if cut.returncode != 0 or not wav_chunk.exists():
                continue
            segs = transcribe_with_faster_whisper(wav_chunk, settings, logger, timeout=120)
            for s in segs:
                all_segments.append({
                    "start": round(float(s["start"]) + start, 2),
                    "end": round(float(s["end"]) + start, 2),
                    "text": s["text"],
                })
    return all_segments


def _select_with_claude(
    segments: list[dict],
    peak_secs: list[tuple[int, float]],
    meta: dict,
    duration: float,
    settings: Settings,
    logger: RunLogger,
) -> list[ClipCandidate]:
    """Usa agy (Antigravity CLI), Claude Code o Gemini para elegir los clips más virales."""
    use_agy = settings.llm_backend == "agy" and agy_available()
    use_gemini = settings.llm_backend == "gemini" and gemini_available()
    use_claude = settings.llm_backend == "claude_code" and claude_available()
    if not use_agy and not use_gemini and not use_claude:
        return []
    if not segments:
        return []

    # Compacta la transcripción para que quepa holgada en contexto
    lines = [f"[{s['start']:.1f}-{s['end']:.1f}] {s['text']}" for s in segments]
    transcript_txt = "\n".join(lines)[:28000]
    peaks_txt = ", ".join(f"{sec}s (rel={val:.2f})" for sec, val in peak_secs[:15])

    schema = {
        "type": "object",
        "properties": {
            "clips": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "start": {"type": "number"},
                        "end": {"type": "number"},
                        "score": {"type": "number"},
                        "title": {"type": "string"},
                        "intro_voice": {"type": "string"},
                        "hook_style": {"type": "string", "enum": list(HOOK_STYLES)},
                        "debate_question": {"type": "string"},
                        "description": {"type": "string"},
                        "hashtags": {"type": "array", "items": {"type": "string"}},
                    },
                    "required": ["start", "end", "score", "title", "intro_voice", "hook_style", "debate_question", "description", "hashtags"],
                },
            }
        },
        "required": ["clips"],
    }

    winner_hint = ""
    try:
        cache_p = LOGS_DIR / "comunidad_cache.json"
        if cache_p.exists():
            ab = (json.loads(cache_p.read_text(encoding="utf-8")).get("hook_ab") or [])
            win = next((x for x in ab if x.get("winner")), None)
            if win and win.get("style"):
                winner_hint = (
                    f"Dato real de este canal: el estilo '{win['style']}' está liderando en vistas promedio "
                    f"({win.get('avg_views', 0)} views). Úsalo en al menos 1 clip y varía los demás para seguir probando A/B. "
                )
    except Exception:
        pass

    camp = meta.get("campaign") or {}
    system = (
        "Eres un editor experto en clips virales de streamers para Facebook Reels (canal Hoy También). "
        "Elige los momentos con mejor gancho, humor, polémica, sorpresa o emoción real. "
        "Para 'title' (el caption grande arriba del video), escribe un GANCHO DE ALTA CURIOSIDAD (4 a 8 palabras, "
        "impactante, estilo Reels viral, generando intriga sobre lo que pasa en el clip SIN revelar el remate ni mentir "
        "sobre hechos falsos; por ejemplo: 'Le dio 10 segundos y pasó esto', 'Nadie esperaba su reacción en vivo', "
        "'Se puso tenso cuando mencionaron esto'). "
        "Para 'hook_style', clasifica cada clip en uno de: pregunta, polemica, reaccion, dato_impacto o intriga, "
        "variando estilos entre los clips del mismo directo para pruebas A/B reales. "
        f"{winner_hint}"
        "Para 'debate_question', escribe una pregunta corta (6 a 12 palabras) para publicar en comentarios y abrir debate. "
        "Para 'intro_voice', escribe UNA sola oración corta (8 a 15 palabras) en español natural estilo narrador "
        "que introduzca el clip antes de que pase el momento (ej. 'Mira cómo se puso la cosa cuando mencionaron a Ronaldo en vivo.'). "
        "Responde SIEMPRE en español natural, sin emojis excesivos."
    )
    if camp:
        system = (
            "Eres un editor experto en clips virales para TikTok, Reels y YouTube Shorts. Estos clips son para una "
            f"campaña pagada de la marca '{camp.get('marca', '')}' en Content Rewards. Sigue AL PIE DE LA LETRA las "
            "instrucciones de la marca. Elige momentos con gancho fuerte que se entiendan solos y que muestren lo que "
            "la marca quiere. No cambies el sentido de lo que se dice ni inventes hechos. "
            "Escribe 'title', 'description' e 'intro_voice' en el MISMO idioma en que se habla en el video. "
            "'title' es un gancho corto (4 a 8 palabras). 'description' es el texto de la publicación: 1 o 2 frases y, "
            "al final, OBLIGATORIAMENTE los hashtags que pide la marca. Sin emojis excesivos."
        )
    brief = ""
    if camp:
        brief = (
            f"INSTRUCCIONES DE LA CAMPAÑA ({camp.get('nombre', '')}):\n{(camp.get('brief') or camp.get('descripcion', ''))[:6000]}\n"
            f"Hashtags obligatorios: {' '.join(camp.get('hashtags') or []) or '(ninguno)'}\n\n"
        )
    prompt = brief + (
        f"Streamer: {meta.get('streamer_name', 'Streamer')} ({meta.get('handle', '')})\n"
        f"Título del directo: {meta.get('title', '')}\n"
        f"Duración total: {duration:.1f} s\n"
        f"Cantidad de clips a elegir: {settings.clips_per_stream}\n"
        f"Duración ideal por clip: entre {settings.clip_min_seconds} y {settings.clip_max_seconds} s\n"
        f"Picos fuertes de audio (referencia): {peaks_txt}\n\n"
        f"Transcripción con tiempos:\n{transcript_txt}\n\n"
        "Devuelve SOLO un JSON válido con la clave 'clips' (cada elemento con start, end, score, title, description, hashtags), SIN solaparse."
    )

    try:
        if use_agy:
            logger.log("momentos", f"Analizando transcripción con agy ({settings.agy_model})...")
            out = ask_agy_json(settings, system=system, prompt=prompt, schema=schema)
        elif use_gemini:
            logger.log("momentos", f"Analizando transcripción con Gemini ({settings.gemini_model})...")
            out = ask_gemini_json(settings, system=system, prompt=prompt)
        else:
            logger.log("momentos", f"Analizando transcripción con Claude Code ({settings.claude_code_model})...")
            out = ask_claude_json(settings, system=system, prompt=prompt, schema=schema)
    except Exception as exc:
        provider = "agy" if use_agy else ("Gemini" if use_gemini else "Claude Code")
        logger.log("momentos", f"{provider} no respondió; uso picos de audio ({exc})")
        return []

    selected: list[ClipCandidate] = []
    # A veces la IA puntúa de 0 a 1 en vez de 1 a 10
    try:
        notas = [float(c.get("score", 8.0)) for c in out.get("clips", [])]
        if notas and max(notas) <= 1.0:
            for c in out["clips"]:
                c["score"] = float(c.get("score", 0.8)) * 10
    except (TypeError, ValueError):
        pass
    for idx, item in enumerate(out.get("clips", [])[: settings.clips_per_stream], 1):
        start = max(0.0, float(item.get("start", 0.0)))
        end = min(duration, float(item.get("end", start + 25.0)))
        if end - start < 8:
            end = min(duration, start + max(settings.clip_min_seconds, 15))
        score = round(max(1.0, min(10.0, float(item.get("score", 8.0)))), 1)
        tags = [
            "#" + str(t).strip().lstrip("#").replace(" ", "")
            for t in item.get("hashtags", [])
            if str(t).strip()
        ]
        if camp:
            for req in reversed(camp.get("hashtags") or []):
                if req.lower() not in [t.lower() for t in tags]:
                    tags.insert(0, req)
        elif "#hoytambien" not in [t.lower() for t in tags]:
            tags.insert(0, "#hoytambien")
        title = str(item.get("title", f"Momento viral de {meta.get('streamer_name', 'Streamer')}")).strip()
        raw_style = str(item.get("hook_style") or "").strip().lower()
        hook_style = raw_style if raw_style in HOOK_STYLES else classify_hook_style(title)
        debate_q = str(item.get("debate_question") or "").strip() or _default_debate_question(
            hook_style, meta.get("streamer_name", "el streamer")
        )
        intro_voice = str(item.get("intro_voice") or title).strip()
        desc = str(item.get("description", title)).strip()
        if camp:
            faltan = [h for h in (camp.get("hashtags") or []) if h.lower() not in desc.lower()]
            if faltan:
                desc = desc.rstrip() + "\n" + " ".join(faltan)
        elif "Créditos:" not in desc:
            desc += f"\n\nCréditos: {meta.get('streamer_name', '')} ({meta.get('handle', '')})\n" + " ".join(tags[:8])
        selected.append(
            ClipCandidate(
                index=idx,
                start=round(start, 2),
                end=round(end, 2),
                duration=round(end - start, 2),
                score=score,
                peak_second=round((start + end) / 2, 1),
                title=title,
                description=desc,
                hashtags=tags[:8],
                intro_voice=intro_voice,
                hook_style=hook_style,
                debate_question=debate_q,
            )
        )
    return selected


def detect_highlights(
    video_path: Path,
    meta: dict,
    settings: Settings,
    logger: RunLogger,
    exclude_ranges: list[tuple[float, float]] | None = None,
) -> list[ClipCandidate]:
    """Encuentra los mejores clips combinando Whisper + IA (con respaldo de energía RMS)."""
    duration = probe_duration(video_path)
    if duration <= 5:
        raise RuntimeError(f"Video demasiado corto o ilegible: {video_path}")

    min_len = min(settings.clip_min_seconds, max(8, int(duration)))
    max_len = min(settings.clip_max_seconds, max(min_len, int(duration)))
    target_len = min(max_len, max(min_len, 28))

    logger.log("momentos", f"Analizando energía de audio ({duration:.0f} s)...")
    write_progress(
        active=True,
        stage="momentos",
        percent=15.0,
        detail=f"Analizando energía de audio ({duration:.0f} s)...",
        streamer=meta.get("streamer_name", ""),
    )
    energies = compute_energy_profile(video_path)
    peak_secs: list[tuple[int, float]] = []
    if energies:
        max_e = max(energies) or 1.0
        peak_secs = sorted(((i, v / max_e) for i, v in enumerate(energies)), key=lambda x: x[1], reverse=True)

    excluded = list(exclude_ranges or [])
    if excluded:
        logger.log("momentos", f"Excluyendo {len(excluded)} tramo(s) ya usados para buscar otros clips.")

    # Si hay Whisper + IA (agy, Claude Code o Gemini) activos y no es video demo sintético, analiza el contenido real
    ai_ready = (
        (settings.llm_backend == "agy" and agy_available())
        or (settings.llm_backend == "claude_code" and claude_available())
        or (settings.llm_backend == "gemini" and gemini_available())
    )
    if (
        not meta.get("is_demo")
        and ai_ready
        and find_whisper_python()
    ):
        if duration > 720 and peak_secs:
            logger.log("momentos", f"Video largo ({duration/60:.0f} min): transcribiendo top 8 picos con faster-whisper ({settings.whisper_model})...")
            segments = _transcribe_top_windows(
                video_path,
                peak_secs,
                duration,
                settings,
                logger,
                streamer_name=meta.get("streamer_name", ""),
                max_windows=8,
                window_len=55.0,
                exclude_ranges=excluded,
            )
        else:
            logger.log("momentos", f"Transcribiendo con faster-whisper ({settings.whisper_model})...")
            write_progress(
                active=True,
                stage="momentos",
                percent=40.0,
                detail=f"Transcribiendo con faster-whisper ({settings.whisper_model})...",
                streamer=meta.get("streamer_name", ""),
            )
            segments = transcribe_with_faster_whisper(video_path, settings, logger, timeout=300)
        if segments:
            logger.log("momentos", f"Transcripción lista ({len(segments)} segmentos).")
            if settings.llm_backend == "agy":
                ai_label = f"agy ({settings.agy_model})"
            elif settings.llm_backend == "gemini":
                ai_label = f"Gemini ({settings.gemini_model})"
            else:
                ai_label = f"Claude Code ({settings.claude_code_model})"
            write_progress(
                active=True,
                stage="momentos",
                percent=75.0,
                detail=f"{ai_label} eligiendo mejores clips...",
                streamer=meta.get("streamer_name", ""),
            )
            ai_clips = _select_with_claude(segments, peak_secs, meta, duration, settings, logger)
            if ai_clips:
                ai_clips.sort(key=lambda c: c.score, reverse=True)
                logger.log("momentos", f"{ai_label} seleccionó {len(ai_clips)} clips virales.")
                write_progress(
                    active=True,
                    stage="momentos",
                    percent=100.0,
                    detail=f"{ai_label} seleccionó {len(ai_clips)} clips virales.",
                    streamer=meta.get("streamer_name", ""),
                )
                return ai_clips

    clips: list[ClipCandidate] = []
    if energies:
        max_e = max(energies) or 1.0
        # Ordena segundos de mayor energía a menor
        ranked = sorted(enumerate(energies), key=lambda x: x[1], reverse=True)
        used_ranges: list[tuple[float, float]] = []

        for sec, val in ranked:
            if len(clips) >= settings.clips_per_stream:
                break
            # Evitar extremos sin contexto si el video es suficientemente largo
            start = max(0.0, float(sec) - target_len * 0.35)
            end = min(duration, start + target_len)
            if end - start < min_len:
                start = max(0.0, end - min_len)

            overlap = any(not (end <= u_s + 3 or start >= u_e - 3) for u_s, u_e in used_ranges)
            if overlap:
                continue
            if excluded and any(not (end <= u_s + 3 or start >= u_e - 3) for u_s, u_e in excluded):
                continue

            used_ranges.append((start, end))
            norm_score = round(min(10.0, 5.5 + (val / max_e) * 4.5), 1)
            idx = len(clips) + 1
            title, desc, tags = _build_copy(
                meta.get("streamer_name", "Streamer"),
                meta.get("handle", "@streamer"),
                meta.get("tags", []),
                idx,
                norm_score,
            )
            h_style = classify_hook_style(title)
            clips.append(
                ClipCandidate(
                    index=idx,
                    start=round(start, 2),
                    end=round(end, 2),
                    duration=round(end - start, 2),
                    score=norm_score,
                    peak_second=float(sec),
                    title=title,
                    description=desc,
                    hashtags=tags,
                    hook_style=h_style,
                    debate_question=_default_debate_question(h_style, meta.get("streamer_name", "el streamer")),
                )
            )
    else:
        # Fallback por segmentos espaciados si no hay pista de audio legible
        count = max(1, min(settings.clips_per_stream, int(duration // target_len) or 1))
        step = duration / count
        for i in range(count):
            start = round(i * step, 2)
            end = round(min(duration, start + target_len), 2)
            idx = i + 1
            title, desc, tags = _build_copy(
                meta.get("streamer_name", "Streamer"),
                meta.get("handle", "@streamer"),
                meta.get("tags", []),
                idx,
                7.0,
            )
            h_style = classify_hook_style(title)
            clips.append(
                ClipCandidate(
                    index=idx,
                    start=start,
                    end=end,
                    duration=round(end - start, 2),
                    score=7.0,
                    peak_second=round((start + end) / 2, 1),
                    title=title,
                    description=desc,
                    hashtags=tags,
                    hook_style=h_style,
                    debate_question=_default_debate_question(h_style, meta.get("streamer_name", "el streamer")),
                )
            )

    clips.sort(key=lambda c: c.score, reverse=True)
    logger.log("momentos", f"Detectados {len(clips)} momentos destacados.")
    return clips


def transcribe_clip_srt(
    clip_mp4: Path,
    srt_path: Path,
    settings: Settings,
    logger: RunLogger,
) -> bool:
    """Genera subtítulos .srt con faster-whisper (o whisper CLI si existe)."""
    if not settings.auto_subtitles:
        return False

    if find_whisper_python():
        segs = transcribe_with_faster_whisper(clip_mp4, settings, logger, srt_path=srt_path)
        return bool(segs and srt_path.exists())

    whisper_bin = find_bin("whisper")
    if not whisper_bin:
        logger.log("editor", "Whisper no disponible; clip se exporta sin subtítulos quemados.")
        return False
    cmd = [
        whisper_bin,
        str(clip_mp4),
        "--model", settings.whisper_model,
        "--output_format", "srt",
        "--output_dir", str(srt_path.parent),
        "--fp16", "False",
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, timeout=300)
    expected = srt_path.parent / f"{clip_mp4.stem}.srt"
    if proc.returncode == 0 and expected.exists():
        if expected != srt_path:
            expected.replace(srt_path)
        return True
    return False
