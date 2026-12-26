#!/bin/bash
# Doble clic: abre el panel web local de Hoy También Clips (http://localhost:8770)
cd "$(dirname "$0")"
PY=python3; [ -x "../.venv/bin/python" ] && PY="../.venv/bin/python"
if ! curl -s -o /dev/null http://localhost:8770/api/estado; then
  mkdir -p logs
  nohup "$PY" panel.py > logs/panel.txt 2>&1 &
  sleep 1.5
fi
open "http://localhost:8770"
echo "Panel abierto en http://localhost:8770"
sleep 2

exit 0
