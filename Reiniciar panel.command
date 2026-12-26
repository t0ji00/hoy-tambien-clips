#!/bin/bash
# Doble clic: reinicia el panel de Hoy También Clips (carga los cambios de código nuevos)
cd "$(dirname "$0")"
PY=python3; [ -x "../.venv/bin/python" ] && PY="../.venv/bin/python"
PIDS=$(lsof -ti tcp:8770 -sTCP:LISTEN 2>/dev/null)
if [ -n "$PIDS" ]; then
  echo "Deteniendo panel anterior ($PIDS)..."
  kill $PIDS 2>/dev/null
  sleep 1.5
fi
mkdir -p logs
nohup "$PY" panel.py > logs/panel.txt 2>&1 &
for i in 1 2 3 4 5 6 7 8 9 10; do
  curl -s -o /dev/null http://localhost:8770/api/estado && break
  sleep 0.5
done
open "http://localhost:8770"
echo "Panel reiniciado en http://localhost:8770"
sleep 2
exit 0
