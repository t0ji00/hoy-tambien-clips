#!/bin/bash
# Doble clic: busca directos nuevos, extrae clips 9:16 y los manda a la cola de revisión.
cd "$(dirname "$0")"
PY=python3; [ -x "../.venv/bin/python" ] && PY="../.venv/bin/python"
"$PY" -m hoyclips --mode auto
echo ""
echo "Listo. Revisa los clips en http://localhost:8770"
read -n 1 -s -r -p "Presiona una tecla para cerrar..."

exit 0
