"""Helper de transcripción local con faster-whisper (usa el .venv-voz de Trendverso si existe).

Uso CLI (invocado automáticamente por hoyclips/clipper.py):
  python whisper_helper.py <video_o_audio> <salida.json> [--srt <salida.srt>] [--model small]
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import tempfile
from pathlib import Path


def _fmt_srt_time(seconds: float) -> str:
    ms = int(round(max(0.0, seconds) * 1000))
    hh, rem = divmod(ms, 3600000)
    mm, rem = divmod(rem, 60000)
    ss, ms = divmod(rem, 1000)
    return f"{hh:02d}:{mm:02d}:{ss:02d},{ms:03d}"


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("media")
    parser.add_argument("out_json")
    parser.add_argument("--srt", default="")
    parser.add_argument("--model", default=os.environ.get("WHISPER_MODEL", "small"))
    parser.add_argument("--lang", default="")
    args = parser.parse_args()

    from faster_whisper import WhisperModel

    media_path = Path(args.media)
    with tempfile.TemporaryDirectory() as td:
        wav_path = Path(td) / "audio.wav"
        subprocess.run(
            ["ffmpeg", "-v", "error", "-y", "-i", str(media_path), "-vn", "-ac", "1", "-ar", "16000", str(wav_path)],
            check=True,
        )
        model = WhisperModel(args.model, device="cpu", compute_type="int8")
        kwargs = {"vad_filter": True, "beam_size": 1, "best_of": 1}
        if args.lang:
            kwargs["language"] = args.lang
        segs_iter, info = model.transcribe(str(wav_path), **kwargs)
        segments = []
        for s in segs_iter:
            txt = s.text.strip()
            if not txt:
                continue
            segments.append({
                "start": round(float(s.start), 2),
                "end": round(float(s.end), 2),
                "text": txt,
            })

    payload = {
        "language": getattr(info, "language", ""),
        "segments": segments,
    }
    Path(args.out_json).write_text(json.dumps(payload, ensure_ascii=False, indent=2), encoding="utf-8")

    if args.srt:
        lines = []
        for i, seg in enumerate(segments, 1):
            lines.append(str(i))
            lines.append(f"{_fmt_srt_time(seg['start'])} --> {_fmt_srt_time(seg['end'])}")
            lines.append(seg["text"])
            lines.append("")
        Path(args.srt).write_text("\n".join(lines), encoding="utf-8")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
