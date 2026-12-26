"""CLI de Hoy También Clips.

Ejemplos:
  python -m hoyclips --demo
  python -m hoyclips --mode auto
  python -m hoyclips --mode url --url "https://www.youtube.com/watch?v=..." --streamer "Canal de ejemplo"
  python -m hoyclips --mode file --file "/ruta/video.mp4" --streamer "Canal de ejemplo"
"""
from __future__ import annotations

import argparse
import sys

from .pipeline import run_pipeline


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Hoy También Clips — radar, recorte y cola")
    parser.add_argument("--mode", choices=["auto", "url", "file"], default="auto")
    parser.add_argument("--url", default=None, help="Enlace directo de YouTube/Twitch/Kick")
    parser.add_argument("--file", default=None, help="Ruta a un archivo de video local")
    parser.add_argument("--streamer", default=None, help="Nombre del streamer para etiqueta")
    parser.add_argument("--filter", default=None, help="Filtrar por id de streamer en modo auto")
    parser.add_argument("--demo", action="store_true", help="Ejecuta un flujo demo local sin descargar")
    parser.add_argument("--clean", action="store_true", help="Elimina clips antiguos del mismo video antes de rehacer")
    parser.add_argument("--exclude-used", action="store_true", help="Omite tramos ya usados para sacar clips distintos")
    parser.add_argument("--campaign", default=None, help="Id de campaña de Content Rewards (clips para esa campaña)")
    args = parser.parse_args(argv)

    result = run_pipeline(
        mode=args.mode,
        url=args.url,
        file_path=args.file,
        streamer_name=args.streamer,
        streamer_filter=args.filter,
        demo=args.demo,
        clean=args.clean,
        exclude_used=args.exclude_used,
        campaign_id=args.campaign,
    )
    return 0 if result.get("ok") else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
