#!/bin/bash
# Doble clic: autoriza tu canal de YouTube (el acceso se guarda en credentials/youtube_token.json).
. "$(dirname "$0")/_programa.sh"
"$HOY" youtube
echo ""
read -n 1 -s -r -p "Presiona una tecla para cerrar..."
exit 0
