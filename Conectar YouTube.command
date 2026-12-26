#!/bin/bash
# Doble clic: autoriza tu canal de YouTube "Hoy También" (token aislado en credentials/youtube_token.json).
cd "$(dirname "$0")"
PY=python3; [ -x "../.venv/bin/python" ] && PY="../.venv/bin/python"
"$PY" -m hoyclips.youtube
echo ""
read -n 1 -s -r -p "Presiona una tecla para cerrar..."

exit 0
