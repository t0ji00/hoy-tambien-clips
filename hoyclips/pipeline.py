"""Orquestador del flujo automático de Hoy También Clips."""
from __future__ import annotations

import hashlib
import time
from datetime import datetime
from pathlib import Path

from .clipper import detect_highlights
from .config import (
    LOGS_DIR,
    OUTPUT_DIR,
    PAUSE_FILE,
    RunLogger,
    Settings,
    load_processed,
    load_queue,
    save_processed,
    write_progress,
)
from .downloader import download_stream, import_local_file
from .editor import render_vertical_clip
from .publisher import enqueue_clips, purge_clips_for_stream
from .radar import StreamCandidate, find_streams, note_failure


def _make_url_candidate(url: str, streamer_name: str = "Directo") -> StreamCandidate:
    digest = hashlib.sha1(url.encode("utf-8")).hexdigest()[:10]
    handle = "@" + (streamer_name.lower().replace(" ", "") or "hoytambien")
    return StreamCandidate(
        id=f"url-{digest}",
        title=f"Importado de enlace ({streamer_name})",
        url=url,
        streamer_id=streamer_name.lower().replace(" ", "") or "importado",
        streamer_name=streamer_name or "Directo",
        handle=handle,
        platform="url",
        duration=0.0,
        view_count=0,
        upload_date=datetime.now().strftime("%Y%m%d"),
        tags=["clips", "hoytambien"],
    )


def _process_single(
    candidate: StreamCandidate,
    video_path: Path,
    meta: dict,
    settings: Settings,
    logger: RunLogger,
    clean: bool = False,
    exclude_used: bool = False,
) -> list[dict]:
    if PAUSE_FILE.exists():
        logger.log("sistema", "Ejecución detenida por archivo logs/PAUSA.")
        return []

    out_dir = OUTPUT_DIR / candidate.id
    exclude_ranges: list[tuple[float, float]] = []
    if exclude_used:
        for item in load_queue():
            if item.get("stream_id") == candidate.id or item.get("source_url") == candidate.url:
                try:
                    exclude_ranges.append((float(item.get("start", 0)), float(item.get("end", 0))))
                except (TypeError, ValueError):
                    pass

    if clean:
        removed = purge_clips_for_stream(candidate.id, out_dir)
        logger.log("editor", f"Limpiados {removed} clip(s) antiguos antes de rehacer edición.")

    t0 = time.time()
    write_progress(
        active=True,
        stage="momentos",
        percent=None,
        detail=f"Analizando {candidate.streamer_name} (audio + Whisper + IA)...",
        streamer=candidate.streamer_name,
    )
    highlights = detect_highlights(video_path, meta, settings, logger, exclude_ranges=exclude_ranges)
    camp = meta.get("campaign") or {}
    if camp:
        # Garantiza los hashtags que pide la marca y quita la marca propia
        req = list(camp.get("hashtags") or [])
        for h in highlights:
            tags = [t for t in (h.hashtags or []) if t.lower() != "#hoytambien"]
            for r in reversed(req):
                if r.lower() not in [t.lower() for t in tags]:
                    tags.insert(0, r)
            h.hashtags = tags[:8]
            desc = (h.description or h.title or "").split("\n\nCréditos:")[0]
            faltan = [r for r in req if r.lower() not in desc.lower()]
            h.description = (desc.rstrip() + ("\n" + " ".join(faltan) if faltan else "")).strip()
            extra = (camp.get("caption_extra") or "").strip()
            ya = h.description.lower().split()
            faltan = [t for t in extra.split() if t.lower() not in ya]
            if faltan:
                h.description = (h.description + "\n" + " ".join(faltan)).strip()
    write_progress(active=True, stage="momentos", percent=100.0, detail=f"{len(highlights)} momento(s) detectado(s).", streamer=candidate.streamer_name)
    logger.log("sistema", f"✓ momentos ({time.time() - t0:.1f} s)")

    t1 = time.time()
    rendered: list[dict] = []
    total_h = max(1, len(highlights))
    for i, clip in enumerate(highlights, 1):
        if PAUSE_FILE.exists():
            logger.log("sistema", "Ejecución pausada durante el render.")
            break
        write_progress(
            active=True,
            stage="editor",
            percent=round(((i - 1) / total_h) * 100.0, 1),
            detail=f"Renderizando clip {i}/{total_h} de {candidate.streamer_name}...",
            streamer=candidate.streamer_name,
        )
        rec = render_vertical_clip(video_path, clip, out_dir, meta, settings, logger)
        rendered.append(rec)
        write_progress(
            active=True,
            stage="editor",
            percent=round((i / total_h) * 100.0, 1),
            detail=f"Renderizado clip {i}/{total_h} de {candidate.streamer_name}",
            streamer=candidate.streamer_name,
        )
    logger.log("sistema", f"✓ editor ({time.time() - t1:.1f} s)")

    t2 = time.time()
    write_progress(
        active=True,
        stage="publicador",
        percent=100.0,
        detail=f"Encolando {len(rendered)} clip(s) para revisión...",
        streamer=candidate.streamer_name,
    )
    enqueue_clips(rendered, settings, logger)
    logger.log("sistema", f"✓ publicador ({time.time() - t2:.1f} s)")

    if not candidate.is_demo:
        processed = load_processed()
        processed[candidate.id] = {
            "streamer": candidate.streamer_name,
            "title": meta.get("title", candidate.title),
            "url": candidate.url,
            "clips": len(rendered),
            "processed_at": datetime.now().isoformat(timespec="seconds"),
        }
        save_processed(processed)

    return rendered


def run_pipeline(
    mode: str = "auto",
    url: str | None = None,
    file_path: str | None = None,
    streamer_name: str | None = None,
    streamer_filter: str | None = None,
    demo: bool = False,
    clean: bool = False,
    exclude_used: bool = False,
    campaign_id: str | None = None,
) -> dict:
    """Ejecuta el pipeline completo y devuelve un resumen."""
    settings = Settings.load()
    stamp = datetime.now().strftime("%Y-%m-%d-%H%M%S")
    log_path = LOGS_DIR / f"{stamp}.log"
    logger = RunLogger(log_path)

    if PAUSE_FILE.exists():
        PAUSE_FILE.unlink(missing_ok=True)

    logger.log("sistema", f"Iniciando Hoy También Clips (modo={mode}, demo={demo})")
    write_progress(active=True, stage="radar", percent=5.0, detail="Buscando directos nuevos...", reset=True)
    all_clips: list[dict] = []

    try:
        campaign = None
        if campaign_id:
            from .campanas import campaign_for_clips

            campaign = campaign_for_clips(campaign_id)
            if not campaign:
                raise RuntimeError(f"No se encontró la campaña {campaign_id} en Content Rewards.")
            streamer_name = streamer_name or campaign.get("marca") or campaign.get("nombre")
            logger.log("radar", f"Campaña Content Rewards: {campaign['nombre']} ({campaign['marca']})")
        camp_meta = (
            {k: campaign.get(k) for k in ("id", "nombre", "marca", "descripcion", "hashtags", "plataformas",
                                           "cpm_max", "url", "brief", "logo", "caption_extra")}
            if campaign else None
        )

        if mode == "file" and file_path:
            t0 = time.time()
            cand, vpath, meta = import_local_file(
                Path(file_path).expanduser(),
                streamer_name or "Local",
                logger,
            )
            if camp_meta:
                meta["campaign"] = camp_meta
            logger.log("sistema", f"✓ descarga ({time.time() - t0:.1f} s)")
            all_clips.extend(_process_single(cand, vpath, meta, settings, logger, clean=clean, exclude_used=exclude_used))

        elif mode == "url" and url:
            cand = _make_url_candidate(url, streamer_name or "Importado")
            if campaign:
                cand.id = f"cr-{campaign['id'][:8]}-{cand.id.split('-', 1)[-1]}"
                cand.tags = [t.lstrip("#") for t in campaign.get("hashtags", [])] or ["clips"]
            logger.log("radar", f"Enlace recibido: {url}")
            t0 = time.time()
            vpath, meta = download_stream(cand, settings, logger)
            if camp_meta:
                meta["campaign"] = camp_meta
            logger.log("sistema", f"✓ descarga ({time.time() - t0:.1f} s)")
            all_clips.extend(_process_single(cand, vpath, meta, settings, logger, clean=clean, exclude_used=exclude_used))

        else:
            t0 = time.time()
            candidates = find_streams(
                logger=logger,
                max_streams=settings.max_streams_per_run,
                streamer_filter=streamer_filter,
                demo=demo,
            )
            write_progress(active=True, stage="radar", percent=100.0, detail=f"Radar listo ({len(candidates)} directo(s)).")
            logger.log("sistema", f"✓ radar ({time.time() - t0:.1f} s)")
            if not candidates:
                logger.log("sistema", "No hay directos nuevos para procesar en esta corrida.")
                return {"ok": True, "clips": 0, "log": str(log_path)}

            for cand in candidates:
                if PAUSE_FILE.exists():
                    logger.log("sistema", "Pausa detectada; fin de corrida.")
                    break
                td = time.time()
                try:
                    vpath, meta = download_stream(cand, settings, logger)
                    logger.log("sistema", f"✓ descarga ({time.time() - td:.1f} s)")
                    all_clips.extend(_process_single(cand, vpath, meta, settings, logger))
                except Exception as exc:
                    err_txt = str(exc)
                    if "will begin in" in err_txt.lower() or "premiere" in err_txt.lower():
                        logger.log("radar", f"Omitido {cand.id}: el directo aún no comienza.")
                    else:
                        logger.log("error", f"Omitido {cand.streamer_name} ({cand.id}): {err_txt[:220]}")
                        note_failure(cand.id)
                    continue

        logger.log("sistema", f"Listo: {len(all_clips)} clip(s) generados y enviados a revisión.")
        write_progress(active=False, stage="", percent=100.0, detail=f"Listo: {len(all_clips)} clip(s) generados.")
        return {"ok": True, "clips": len(all_clips), "log": str(log_path)}
    except Exception as exc:
        logger.log("error", f"Falló el flujo: {exc}")
        write_progress(active=False, stage="", percent=None, detail=f"Error: {str(exc)[:140]}")
        return {"ok": False, "error": str(exc), "clips": len(all_clips), "log": str(log_path)}
