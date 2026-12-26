# Lo usan los accesos directos: deja en HOY la ruta del programa y lo compila si hace falta.
cd "$(dirname "$0")" || exit 1
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"
HOY=target/release/hoyclips
if [ ! -x "$HOY" ] || [ -n "$(find src Cargo.toml -newer "$HOY" -print -quit)" ]; then
  if ! command -v cargo >/dev/null; then
    echo "Falta Rust. Abre «Instalar dependencias.command» primero."
    read -n 1 -s -r; exit 1
  fi
  echo "Preparando el programa..."
  cargo build --release || { echo "No se pudo preparar."; read -n 1 -s -r; exit 1; }
fi
HOY="$PWD/$HOY"

abrir_panel() {
  mkdir -p logs
  nohup "$HOY" panel > logs/panel.txt 2>&1 &
  for _ in 1 2 3 4 5 6 7 8 9 10; do
    curl -s -o /dev/null http://localhost:8770/api/estado && break
    sleep 0.5
  done
}
