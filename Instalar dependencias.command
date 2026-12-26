#!/bin/bash
# Doble clic: instala yt-dlp en tu Mac (necesario para buscar y bajar directos).
cd "$(dirname "$0")"
if command -v brew >/dev/null 2>&1; then
  brew install yt-dlp
else
  python3 -m pip install --user -U yt-dlp
fi
echo ""
echo "yt-dlp listo. (Opcional: para subtítulos locales puedes instalar openai-whisper.)"
read -n 1 -s -r -p "Presiona una tecla para cerrar..."

exit 0
