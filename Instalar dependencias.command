#!/bin/bash
# Doble clic: instala lo que usa el programa (Rust, ffmpeg y yt-dlp) y los subtítulos con Whisper.
cd "$(dirname "$0")" || exit 1
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
if ! command -v brew >/dev/null; then
  echo "Instala primero Homebrew: https://brew.sh"
  read -n 1 -s -r; exit 1
fi
for p in ffmpeg yt-dlp; do command -v $p >/dev/null || brew install $p; done
command -v cargo >/dev/null || brew install rust
if [ ! -x .venv-voz/bin/python ]; then
  python3 -m venv .venv-voz && .venv-voz/bin/pip install -r requirements.txt
fi
. ./_programa.sh
echo ""
echo "Todo listo."
read -n 1 -s -r -p "Presiona una tecla para cerrar..."
exit 0
