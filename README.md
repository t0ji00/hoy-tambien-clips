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

## Qué hace

**Encontrar y recortar**
- **Radar** (`radar.py`): busca directos y videos recientes de los canales que sigues, en [config/streamers.json](config/streamers.json). También acepta un enlace o un archivo local.
- **Descarga** (`downloader.py`): baja el material con `yt-dlp`, con límites de duración y resolución.
- **Momentos virales** (`clipper.py`, `llm.py`): encuentra los picos de audio y, si eliges un modelo de IA, decide cuáles valen la pena y escribe título, gancho, descripción y hashtags.

**Editar**
- **Formato 9:16** (`editor.py`): vertical de 1080x1920 con la marca, el nombre del canal, subtítulos con Whisper, audio a -14 LUFS, portada y un cierre que pide seguir la cuenta.
- **Editor de efectos** (`effects.py`): zooms, círculos y flechas en el momento exacto, y diseños normal, pantalla dividida o streamer grande.
- **Voz de introducción** (`voice.py`): ElevenLabs o Chatterbox.
- **Revisión de audio** (`copyright_check.py`): avisa en local si el clip parece llevar música protegida.

**Publicar**
- **Cola de revisión** (`publisher.py`): aprobar, descartar, volver a editar, cambiar la miniatura y publicar.
- **Redes**: Facebook Reels (`facebook.py`), YouTube Shorts (`youtube.py`) y TikTok a través de Buffer (`tiktok.py`). Cada red se conecta, se comprueba y se apaga por separado en el panel (`conexiones.py`).
- **Piloto automático** (`piloto.py`): cada 5 minutos revisa el flujo y procesa un solo material a la vez. Tiene separación entre subidas y máximo por día.
- **Horas pico** (`horario.py`): calcula las mejores horas con tus propios resultados y puede publicar solo en ellas.
- **Reparto por red**: reserva Facebook y TikTok para unos canales y manda los demás a YouTube.

**Medir y crecer**
- **Comunidad** (`comunidad.py`): vistas, seguidores, comentarios con respuesta sugerida por IA, comparación de ganchos, recomendaciones y candidatos a segunda parte.
- **Campañas** (`campanas.py`): busca campañas de Content Rewards, crea clips para ellas y avisa del plazo para registrarlos. Estos clips siempre esperan tu aprobación.

## Uso rápido en Mac

1. Doble clic en `Instalar dependencias.command`.
2. Copia `.env.example` a `.env` y ajusta lo que necesites.
3. Doble clic en `Abrir panel.command` y entra en `http://localhost:8770`.

`Buscar y clipear ahora.command` corre el flujo completo, `Conectar YouTube.command` autoriza el canal y `Reiniciar panel.command` carga los cambios de código. El piloto necesita la Mac encendida y el panel abierto. Abre un solo panel a la vez.

## Desde Terminal

```bash
python3 -m hoyclips --demo
python3 -m hoyclips --mode auto
python3 -m hoyclips --mode url --url "https://www.youtube.com/watch?v=..." --streamer "Canal de ejemplo"
python3 -m hoyclips --mode file --file "/ruta/al/video.mp4" --streamer "Canal de ejemplo"
```

`--clean` borra los clips anteriores del mismo video antes de rehacerlos, `--exclude-used` evita los tramos ya usados y `--campaign` crea clips para una campaña.

## Seguridad al publicar

`PUBLISH_DRY_RUN=true` simula las subidas. Cámbialo solo cuando hayas revisado tus cuentas. Las claves van en `.env` y `credentials/`, que git ignora.

## Versión pública

Contiene solo el código. `config/streamers.json` trae un canal de ejemplo: pon los tuyos. En cada canal, `"principal": true` lo reserva para Facebook y TikTok cuando el reparto está activo, y `"excluir_redes"` lista las redes donde no se puede subir. Descarga y publica solo material para el que tengas permiso.

## Licencia

[PolyForm Noncommercial 1.0.0](LICENSE.md): uso y modificación solo para fines no comerciales. La fuente Poppins usa la SIL Open Font License (`marca/fuentes/OFL-Poppins.txt`).
