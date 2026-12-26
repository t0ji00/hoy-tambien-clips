# Hoy También · Clips

Plataforma local independiente (puerto `8770`) para **Hoy También** inspirada en el flujo de AutoClip:

![Panel de Hoy También · Clips](docs/panel.png)

1. **Radar** (`hoyclips/radar.py`): busca directos y VODs recientes de los canales que tú elijas, configurables en [config/streamers.json](config/streamers.json).
2. **Descarga** (`hoyclips/downloader.py`): descarga los directos con `yt-dlp` (acotados en duración y resolución) o importa enlaces/archivos locales.
3. **Momentos virales** (`hoyclips/clipper.py`): detecta los picos de mayor energía de audio con `ffmpeg` (local y gratis) y genera título, descripción y hashtags.
4. **Editor 9:16** (`hoyclips/editor.py`): recorta cada clip, arma formato vertical `1080x1920` (fondo difuminado o recorte central), agrega la marca **Hoy También** + `@streamer`, subtítulos `.srt` con Whisper si está instalado, normaliza audio a `-14 LUFS` y saca portada JPG.
5. **Cola y publicación** (`hoyclips/publisher.py`): guarda todo en `logs/cola.json` para revisión manual desde el panel web. **Por defecto nunca sube sin aprobación** (`PUBLISH_DRY_RUN=true`).

## Uso rápido (Mac)
- **Abrir panel:** doble clic en `Abrir panel.command` → `http://localhost:8770`
- **Instalar `yt-dlp` (y opcional Whisper):** doble clic en `Instalar dependencias.command`
- **Correr flujo automático:** doble clic en `Buscar y clipear ahora.command`

## Desde Terminal
```bash
python3 -m hoyclips --demo
python3 -m hoyclips --mode auto
python3 -m hoyclips --mode url --url "https://www.youtube.com/watch?v=..." --streamer "Alofoke"
python3 -m hoyclips --mode file --file "/ruta/al/video.mp4" --streamer "Ibai"
```

## Notas
- Copia `.env.example` a `.env` para ajustar duración de clips, layout (`blur` o `crop`), límites de descarga o credenciales de publicación real.

## Piloto automático

Se enciende en el panel. Cada 5 minutos el agente vigilante (`hoyclips/piloto.py`) revisa el flujo y procesa
**un solo material a la vez**: lo descarga, crea sus clips, los sube todos seguidos y pasa al siguiente.
Los clips de campañas de Content Rewards quedan en "Por revisar". Necesita la Mac encendida y el panel abierto.

## Versión pública

Contiene solo el código. Las claves van en `.env` y `credentials/`, que git ignora, y `config/streamers.json` trae un canal de ejemplo: pon los tuyos. Descarga y publica solo material para el que tengas permiso.

## Licencia

[PolyForm Noncommercial 1.0.0](LICENSE.md): uso y modificación solo para fines no comerciales. La fuente Poppins usa la SIL Open Font License (`marca/fuentes/OFL-Poppins.txt`).
