#!/bin/bash
# Doble clic: abre el panel web local de Hoy También Clips (http://localhost:8770)
. "$(dirname "$0")/_programa.sh"
curl -s -o /dev/null http://localhost:8770/api/estado || abrir_panel
open "http://localhost:8770"
echo "Panel abierto en http://localhost:8770"
sleep 2
exit 0
