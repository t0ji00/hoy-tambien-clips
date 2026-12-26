#!/bin/bash
# Doble clic: busca directos nuevos, extrae clips 9:16 y los manda a la cola de revisión.
. "$(dirname "$0")/_programa.sh"
"$HOY" --mode auto
echo ""
echo "Listo. Revisa los clips en http://localhost:8770"
read -n 1 -s -r -p "Presiona una tecla para cerrar..."
exit 0
