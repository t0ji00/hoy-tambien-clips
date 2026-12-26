# Hoy También · Clips

Panel local que convierte directos y videos largos en clips verticales: los busca, encuentra los mejores momentos, los edita, los deja en revisión y los publica en Facebook, YouTube y TikTok.

## Capturas

| **Estudio** | **Clips y revisión** |
|---|---|
| ![Estudio](docs/capturas/estudio.png) | ![Clips y revisión](docs/capturas/clips.png) |
| **Editor de efectos** | **Piloto automático y horas pico** |
| ![Editor de efectos](docs/capturas/editor.png) | ![Piloto automático y horas pico](docs/capturas/streamers.png) |
| **Comunidad** | **Campañas de Content Rewards** |
| ![Comunidad](docs/capturas/comunidad.png) | ![Campañas de Content Rewards](docs/capturas/campanas.png) |
| **Conexiones y ajustes** |  |
| ![Conexiones y ajustes](docs/capturas/ajustes.png) |  |

Las capturas usan cuentas, canales, comentarios y cifras inventados.

## En Rust

El programa es un solo ejecutable hecho en Rust, en `src/`. Trae el panel, el flujo de clips, el piloto automático, el dibujo de textos y efectos, y el detector de caras. Usa tres programas externos: `ffmpeg` para el video, `yt-dlp` para las descargas y Whisper para los subtítulos.

Lo único que sigue en Python es `hoyclips/whisper_helper.py`, que transcribe con `faster-whisper`. Si instalas `whisper-cpp` y guardas su modelo en `modelos/`, el programa lo usa y ese archivo ya no hace falta.

## Qué hace

**Encontrar y recortar**
- **Radar** (`radar.rs`): busca directos y videos recientes de los canales que sigues, en [config/streamers.json](config/streamers.json). También acepta un enlace o un archivo local.
- **Descarga** (`downloader.rs`): baja el material con `yt-dlp`, con límites de duración y resolución.
- **Momentos virales** (`clipper.rs`, `llm.rs`): encuentra los picos de audio y, si eliges un modelo de IA, decide cuáles valen la pena y escribe título, gancho, descripción y hashtags.
- **Modelos** (`llm.rs`): en el panel se elige uno, de Gemini o de Claude, para los clips, otro para las respuestas a comentarios y un respaldo que entra solo si el elegido falla o llega a su límite. Ninguna llamada usa servidores MCP ni otras herramientas. Cada una deja su tiempo y sus tokens en `logs/ia.jsonl`.

**Editar**
- **Formato 9:16** (`editor.rs`): vertical de 1080x1920 con la marca, el nombre del canal, subtítulos con Whisper, audio a -14 LUFS, portada y un cierre que pide seguir la cuenta.
- **Marca de agua que se mueve**: pasa por cuatro sitios, 8 segundos en cada uno, lejos del título, los subtítulos y los botones de las apps. El logo de una campaña se queda quieto.
- **Modo ahorro**: no repite la transcripción, no edita cuadros que luego se tiran y arma el clip en una sola pasada. `MODO_AHORRO=0` en `.env` vuelve al modo anterior.
- **Núcleos de bajo consumo**: las tareas editan y transcriben con menos calor y más despacio; el piloto sigue subiendo mientras tanto y arranca antes la tanda siguiente. Si la reserva de clips baja de 75 minutos, pasa solo a velocidad normal y vuelve al ahorro cuando hay reserva. `NUCLEOS_BAJO_CONSUMO=0` lo apaga.
- **Editor de efectos** (`effects.rs`): zooms, círculos y flechas en el momento exacto, y diseños normal, pantalla dividida o streamer grande.
- **Voz de introducción** (`voice.rs`): ElevenLabs o Edge.
- **Revisión de audio** (`copyright.rs`): avisa en local si el clip parece llevar música protegida.

**Publicar**
- **Sin títulos genéricos**: si fallan la transcripción o la IA, o si la IA elige un tramo que no se transcribió, el clip espera revisión.
- **Cola de revisión** (`publisher.rs`): aprobar, descartar, volver a editar, cambiar la miniatura y publicar.
- **Redes**: Facebook Reels (`facebook.rs`), YouTube Shorts (`youtube.rs`) y TikTok a través de Buffer (`tiktok.rs`). Cada red se conecta, se comprueba y se apaga por separado en el panel (`conexiones.rs`).
- **Piloto automático** (`piloto.rs`): cada 5 minutos revisa el flujo y procesa un solo material a la vez. Tiene separación entre subidas y máximo por día.
- **Horas pico** (`horario.rs`): calcula las mejores horas con tus propios resultados y puede publicar solo en ellas.
- **Reparto por red**: reserva Facebook y TikTok para unos canales y manda los demás a YouTube.

**Medir y crecer**
- **Comunidad** (`comunidad.rs`): vistas, seguidores, comentarios con respuesta sugerida por IA, comparación de ganchos, recomendaciones y candidatos a segunda parte.
- **Campañas** (`campanas.rs`): busca campañas de Content Rewards, crea clips para ellas y avisa del plazo para registrarlos. Estos clips siempre esperan tu aprobación.

## Desde el teléfono

El panel solo escucha en esta Mac. Para abrirlo desde el teléfono se comparte con [Tailscale](https://tailscale.com), dentro de tu red privada y sin abrirlo a internet: `tailscale serve --bg --https=8443 http://127.0.0.1:8770`. En `.env`, `PANEL_TAILSCALE` es la dirección exacta que da ese comando (con `:8443`) y `PANEL_CUENTA`, la única cuenta que puede entrar. Si faltan, solo se abre en la Mac. No uses `tailscale funnel`: eso lo haría público, y el panel lo rechaza.

## Uso rápido en Mac

1. Doble clic en `Instalar dependencias.command`: instala Rust, `ffmpeg`, `yt-dlp` y Whisper, y compila el programa.
2. Copia `.env.example` a `.env` y ajusta lo que necesites.
3. Doble clic en `Abrir panel.command` y entra en `http://localhost:8770`.

`Buscar y clipear ahora.command` corre el flujo completo, `Conectar YouTube.command` autoriza el canal y `Reiniciar panel.command` compila y carga los cambios de código. El piloto necesita la Mac encendida y el panel abierto. Abre un solo panel a la vez.

## Desde Terminal

```bash
cargo build --release
target/release/hoyclips panel
target/release/hoyclips --demo
target/release/hoyclips --mode auto
target/release/hoyclips --mode url --url "https://www.youtube.com/watch?v=..." --streamer "Canal de ejemplo"
target/release/hoyclips --mode file --file "/ruta/al/video.mp4" --streamer "Canal de ejemplo"
```

`--clean` borra los clips anteriores del mismo video antes de rehacerlos, `--exclude-used` evita los tramos ya usados y `--campaign` crea clips para una campaña. Las pruebas se corren con `cargo test`.

## Seguridad al publicar

`PUBLISH_DRY_RUN=true` simula las subidas. Cámbialo solo cuando hayas revisado tus cuentas. Las claves van en `.env` y `credentials/`, que git ignora.

## Versión pública

Contiene solo el código. `config/streamers.json` trae un canal de ejemplo: pon los tuyos. En cada canal, `"principal": true` lo reserva para Facebook y TikTok cuando el reparto está activo, y `"excluir_redes"` lista las redes donde no se puede subir. Descarga y publica solo material para el que tengas permiso.

## Licencia

[PolyForm Noncommercial 1.0.0](LICENSE.md): uso y modificación solo para fines no comerciales. La fuente Poppins usa la SIL Open Font License (`marca/fuentes/OFL-Poppins.txt`). El clasificador de caras de OpenCV (`marca/modelos/`) conserva su propia licencia en la cabecera del archivo.
