#!/bin/bash
# Doble clic: reinicia el panel de Hoy También Clips (carga los cambios de código nuevos)
. "$(dirname "$0")/_programa.sh"
PIDS=$(lsof -ti tcp:8770 -sTCP:LISTEN 2>/dev/null)
if [ -n "$PIDS" ]; then
  echo "Deteniendo panel anterior ($PIDS)..."
  kill $PIDS 2>/dev/null
  sleep 1.5
fi
abrir_panel
open "http://localhost:8770"
echo "Panel reiniciado en http://localhost:8770"
sleep 2
exit 0
