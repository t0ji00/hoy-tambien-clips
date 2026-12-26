"""Agente 5: Cola de revisión y publicación (modo seguro por defecto)."""
from __future__ import annotations

import json
import os
import re
from datetime import datetime, timedelta
from pathlib import Path

from .config import RunLogger, Settings, load_queue, save_queue
from . import facebook, tiktok
from .facebook import get_facebook_status, publish_facebook_reel
from .youtube import get_youtube_status, publish_youtube_short


# ---------------------------------------------------------------------------
# YouTube: límite diario de subidas y cola de reintentos
# ---------------------------------------------------------------------------

def _yt_state_path() -> Path:
    from .config import LOGS_DIR

    return LOGS_DIR / "youtube_estado.json"


def youtube_blocked_until() -> datetime | None:
    try:
        data = json.loads(_yt_state_path().read_text(encoding="utf-8"))
        until = datetime.fromisoformat(data.get("blocked_until", ""))
        return until if until > datetime.now() else None
    except Exception:
        return None


def _youtube_block(hours: float, reason: str) -> None:
    until = datetime.now() + timedelta(hours=hours)
    _yt_state_path().write_text(
        json.dumps({"blocked_until": until.isoformat(timespec="seconds"), "reason": reason}, ensure_ascii=False),
        encoding="utf-8",
    )


def _is_youtube_limit_error(msg: str) -> tuple[bool, float]:
    low = msg.lower()
    if "uploadlimitexceeded" in low or "exceeded the number of videos" in low:
        return True, 24.0  # límite de subidas del canal (ventana de 24 h)
    if "quotaexceeded" in low or "exceeded your quota" in low:
        return True, 12.0  # cuota diaria de la API (se reinicia a medianoche hora del Pacífico)
    return False, 0.0


def _has_youtube_ok(item: dict) -> bool:
    return any(l.get("platform") == "youtube" and l.get("ok") for l in item.get("publish_log") or [])


def youtube_pending_clips() -> list[dict]:
    """Clips ya publicados en otras redes que todavía no llegaron a YouTube (más nuevos primero)."""
    out = []
    for c in load_queue():
        if c.get("status") != "publicado" or _has_youtube_ok(c):
            continue
        if not any(l.get("platform") == "youtube" for l in c.get("publish_log") or []):
            continue
        if Path(c.get("video_path", "")).exists() and "youtube" not in blocked_platforms(c):
            out.append(c)
    out.sort(key=lambda c: c.get("created_at", ""), reverse=True)
    return out


def retry_youtube_pending(settings: Settings, logger: RunLogger | None = None, max_items: int = 3) -> dict:
    """Sube a YouTube los clips pendientes, pocos por vez, y se detiene si YouTube pone límite."""
    if "youtube" not in (settings.publish_platforms or []) or settings.publish_dry_run:
        return {"subidos": 0, "pendientes": 0, "bloqueado_hasta": ""}
    blocked = youtube_blocked_until()
    pend = youtube_pending_clips()
    done = 0
    if not blocked:
        for c in pend[:max_items]:
            try:
                res = publish_clip_item(c["clip_id"], settings, logger=logger, only_platforms=["youtube"])
            except Exception as exc:
                if logger:
                    logger.log("error", f"YouTube no subió {c['clip_id']}: {exc}")
                if youtube_blocked_until():
                    break
                continue
            if _has_youtube_ok(res):
                done += 1
                if logger:
                    logger.log("publicador", f"✓ YouTube (pendiente) subido: {c['clip_id']}")
            if youtube_blocked_until():
                break
    blocked = youtube_blocked_until()
    return {
        "subidos": done,
        "pendientes": max(0, len(pend) - done),
        "bloqueado_hasta": blocked.isoformat(timespec="minutes") if blocked else "",
    }


def enqueue_clips(records: list[dict], settings: Settings, logger: RunLogger) -> int:
    """Agrega los clips nuevos a logs/cola.json evitando duplicados."""
    queue = load_queue()
    existing = {item.get("clip_id") for item in queue}
    added = 0
    now = datetime.now().isoformat(timespec="seconds")

    for rec in records:
        cid = rec.get("clip_id")
        if cid in existing:
            continue
        item = dict(rec)
        item["created_at"] = now
        if item.get("campaign"):
            item["status"] = "pendiente_revision"  # campañas: siempre revisión manual
        else:
            item["status"] = "aprobado" if (settings.auto_publish or not settings.require_approval) else "pendiente_revision"
        item["publish_log"] = []
        queue.insert(0, item)
        existing.add(cid)
        added += 1

    save_queue(queue)
    logger.log("publicador", f"Encolados {added} clip(s) en la cola de revisión.")

    if os.environ.get("HT_PILOTO") == "1":
        logger.log("publicador", "El piloto automático los sube en su próxima revisión.")
        return added

    if settings.auto_publish and added > 0:
        block_cr = os.environ.get("BLOCK_HIGH_COPYRIGHT", "false").strip().lower() in {"1", "true", "yes"}
        plats_txt = ", ".join(settings.publish_platforms)
        logger.log("publicador", f"Auto-subida activa: publicando {added} clip(s) en {plats_txt}...")
        for rec in records:
            cid = rec.get("clip_id")
            if not cid or rec.get("campaign"):
                continue  # los clips de campañas esperan tu aprobación
            if block_cr and (rec.get("copyright_check") or {}).get("risk") == "alto":
                q_fix = load_queue()
                for c in q_fix:
                    if c.get("clip_id") == cid:
                        c["status"] = "pendiente_revision"
                save_queue(q_fix)
                logger.log("publicador", f"⚠ {cid} retenido por alto riesgo de música con copyright (revisión manual).")
                continue
            try:
                res = publish_clip_item(cid, settings, logger=logger)
                for plat in settings.publish_platforms:
                    plog = next(
                        (x for x in reversed(res.get("publish_log") or []) if x.get("platform") == plat),
                        {},
                    )
                    if plog.get("ok") and plog.get("url"):
                        logger.log("publicador", f"✓ Publicado en {plat}: {plog['url']}")
                    elif plog.get("mode") == "error":
                        logger.log("error", f"No se pudo auto-subir {cid} a {plat}: {plog.get('error')}")
            except Exception as exc:
                logger.log("error", f"No se pudo auto-subir {cid}: {exc}")

        # Aprovecha la corrida para subir a YouTube clips que quedaron pendientes por el límite
        try:
            r = retry_youtube_pending(settings, logger=logger, max_items=2)
            if r["subidos"] or r["pendientes"]:
                logger.log("publicador", f"YouTube pendientes: {r['subidos']} subido(s), quedan {r['pendientes']}.")
        except Exception as exc:
            logger.log("error", f"Reintento de YouTube falló: {exc}")

    return added


def load_reparto() -> dict:
    """Reparto por red: La Casa de Alofoke 3 en Facebook y TikTok; los demás creadores en YouTube."""
    from .config import CONFIG_DIR

    try:
        data = json.loads((CONFIG_DIR / "reparto.json").read_text(encoding="utf-8"))
    except Exception:
        data = {}
    hasta = str(data.get("hasta") or "")
    vigente = not hasta or datetime.now().strftime("%Y-%m-%d") <= hasta
    return {"activo": bool(data.get("activo")) and vigente, "hasta": hasta}


def save_reparto(activo: bool) -> dict:
    from .config import CONFIG_DIR

    hasta = load_reparto()["hasta"]
    (CONFIG_DIR / "reparto.json").write_text(
        json.dumps({"activo": activo, "hasta": hasta}, indent=2) + "\n", encoding="utf-8")
    return load_reparto()


def blocked_platforms(clip: dict) -> set[str]:
    """Redes donde el dueño del contenido no permite subirlo.

    La Casa de Alofoke 3: autorizada en Facebook, Instagram, TikTok y X; YouTube es exclusivo del canal oficial.
    """
    from .config import load_streamers

    out: set[str] = set()
    for s in load_streamers():
        if s.get("id") == clip.get("streamer_id"):
            out |= {str(p).lower() for p in s.get("excluir_redes") or []}
    texto = " ".join(str(clip.get(k) or "") for k in ("title", "source_title", "description", "streamer_name"))
    es_casa = bool(re.search(r"casa\s+(de\s+)?alofoke|alofoke(['’]s)?\s+(3\s+)?house|\bLCDA\s?3", texto, re.I)) or clip.get("streamer_id") == "casadealofoke3"
    if es_casa:
        out.add("youtube")
    elif not clip.get("campaign") and load_reparto()["activo"]:
        out |= {"facebook", "tiktok"}  # esas redes quedan para La Casa mientras dure la temporada
    return out


def publish_clip_item(
    clip_id: str,
    settings: Settings,
    logger: RunLogger | None = None,
    only_platforms: list[str] | None = None,
) -> dict:
    """Publica un clip aprobado en las plataformas activas (por defecto en modo simulación / dry-run)."""
    queue = load_queue()
    target = next((c for c in queue if c.get("clip_id") == clip_id), None)
    if not target:
        raise KeyError(f"Clip no encontrado: {clip_id}")

    if settings.require_approval and target.get("status") not in {"aprobado", "programado", "publicado_prueba", "publicado"}:
        raise ValueError("El clip debe aprobarse antes de publicarse.")

    now = datetime.now().isoformat(timespec="seconds")
    results = []
    errors = []
    any_real_ok = False
    active_platforms = list(only_platforms or settings.publish_platforms or [])
    if not only_platforms and not settings.publish_dry_run:
        # Una red desconectada se omite en vez de dar error en cada clip
        lista = {"facebook": get_facebook_status, "youtube": get_youtube_status}
        active_platforms = [p for p in active_platforms if p not in lista or lista[p]()["connected"]]
    if not only_platforms and tiktok.active():
        active_platforms.append("tiktok")
    vetadas = blocked_platforms(target)
    if vetadas & set(active_platforms):
        active_platforms = [p for p in active_platforms if p not in vetadas]
        if logger:
            logger.log("publicador", f"{clip_id}: no se sube a {', '.join(sorted(vetadas))} (su dueño no lo permite).")
    if not active_platforms:
        raise ValueError("No hay ninguna red activa que permita este clip. Revisa Conexiones.")
    camp = target.get("campaign") or {}
    if camp and not only_platforms:
        # Solo donde la campaña paga y nosotros podemos subir en automático
        allowed = set(camp.get("plataformas") or [])
        active_platforms = [p for p in active_platforms if p in allowed and p != "facebook"]
        if not active_platforms:
            raise ValueError(
                "Esta campaña no paga en las redes conectadas. Descarga el clip y súbelo a tu TikTok/Instagram, "
                "y regístralo en la campaña en menos de 30 minutos."
            )
    vpath = Path(target.get("video_path", ""))
    cpath = Path(target.get("cover_path", "")) if target.get("cover_path") else None
    title = str(target.get("title") or "Clip Hoy También")
    desc = str(target.get("description") or title)
    hashtags = list(target.get("hashtags") or [])

    for plat in active_platforms:
        if settings.publish_dry_run:
            results.append({"platform": plat, "mode": "dry_run", "ok": True, "at": now})
            continue
        if plat == "facebook":
            try:
                res = publish_facebook_reel(vpath, cpath, desc, logger=logger)
                debate_ok = None
                auto_debate = os.environ.get("AUTO_DEBATE_COMMENT", "true").strip().lower() not in {"0", "false", "no"}
                if auto_debate and not camp and res.get("id"):
                    q_msg = (str(target.get("debate_question") or "").strip()
                             or "¿Qué opinas de lo que pasó aquí? Te leo abajo.")
                    try:
                        _, fb_token, _ = facebook.resolve_facebook_credentials()
                        if fb_token:
                            facebook._post(f"{res['id']}/comments", fb_token, message=q_msg)
                            debate_ok = True
                    except Exception:
                        debate_ok = False
                entry_log = {"platform": "facebook", "mode": "live", "ok": True, **res, "at": now}
                if debate_ok is not None:
                    entry_log["debate_comment_ok"] = debate_ok
                results.append(entry_log)
                any_real_ok = True
            except Exception as exc:
                msg = str(exc)
                results.append({"platform": "facebook", "mode": "error", "ok": False, "error": msg, "at": now})
                errors.append(f"Facebook: {msg}")
        elif plat == "youtube":
            blocked = youtube_blocked_until()
            if blocked:
                msg = f"YouTube puso límite de subidas; se reintentará después de {blocked.strftime('%d/%m %H:%M')}."
                results.append({"platform": "youtube", "mode": "pendiente", "ok": False, "error": msg, "at": now})
                if logger:
                    logger.log("publicador", f"{clip_id}: {msg}")
                continue
            try:
                res = publish_youtube_short(
                    vpath,
                    title,
                    desc,
                    hashtags,
                    privacy=settings.youtube_privacy,
                    logger=logger,
                )
                results.append({"platform": "youtube", "mode": "live", "ok": True, **res, "at": now})
                any_real_ok = True
            except Exception as exc:
                msg = str(exc)
                is_limit, hours = _is_youtube_limit_error(msg)
                if is_limit:
                    _youtube_block(hours, msg[:300])
                    msg = (
                        "YouTube no deja subir más videos por ahora (límite del canal). "
                        f"Queda pendiente y se reintenta en ~{int(hours)} h."
                    )
                results.append({"platform": "youtube", "mode": "error", "ok": False, "error": msg, "at": now})
                errors.append(f"YouTube: {msg}")
        elif plat == "tiktok":
            if any(l.get("platform") == "tiktok" and l.get("ok") for l in target.get("publish_log") or []):
                continue  # ya está en TikTok: no duplicar
            try:
                res = tiktok.publish(vpath, target)
                results.append({"platform": "tiktok", "mode": "live", "ok": True, **res, "at": now})
                any_real_ok = True
            except Exception as exc:
                # Fallo de la cuenta o de la red: queda pendiente y el piloto lo reintenta
                modo = "pendiente" if getattr(exc, "cuenta", False) else "error"
                results.append({"platform": "tiktok", "mode": modo, "ok": False, "error": str(exc), "at": now})
                errors.append(f"TikTok: {exc}")
        else:
            results.append({
                "platform": plat,
                "mode": "pending_credentials",
                "ok": False,
                "message": f"Plataforma no activa todavía ({plat}).",
                "at": now,
            })

    if settings.publish_dry_run:
        target["status"] = "publicado_prueba"
    elif any_real_ok:
        target["status"] = "publicado"
    if not only_platforms:
        target["platforms"] = active_platforms
    target.setdefault("publish_log", []).extend(results)
    target["updated_at"] = now
    if camp and any(r.get("ok") and r.get("url") for r in results):
        from datetime import timedelta as _td

        target["campaign_submit_before"] = (datetime.now() + _td(minutes=30)).isoformat(timespec="seconds")
        target["campaign_submitted"] = False
    # La subida tarda: relee la cola para no pisar cambios hechos mientras tanto
    fresh = load_queue()
    for i, c in enumerate(fresh):
        if c.get("clip_id") == clip_id:
            fresh[i] = target
    save_queue(fresh)

    if logger:
        mode_txt = "prueba (dry-run)" if settings.publish_dry_run else "real"
        logger.log("publicador", f"Clip {clip_id} procesado en modo {mode_txt}.")

    if not settings.publish_dry_run and not any_real_ok and errors:
        raise RuntimeError(" | ".join(errors))
    return target


def delete_clip_item(clip_id: str) -> dict:
    """Elimina un clip de la cola y borra sus archivos locales (.mp4, portada, .srt, .json)."""
    queue = load_queue()
    target = next((c for c in queue if c.get("clip_id") == clip_id), None)
    if not target:
        raise KeyError(f"Clip no encontrado: {clip_id}")

    for key in ("video_path", "cover_path", "srt_path"):
        raw = target.get(key)
        if raw:
            p = Path(raw)
            p.unlink(missing_ok=True)
            if key == "video_path":
                p.with_suffix(".json").unlink(missing_ok=True)

    new_queue = [c for c in queue if c.get("clip_id") != clip_id]
    save_queue(new_queue)
    return {"deleted": clip_id}


def purge_clips_for_stream(stream_id: str, output_dir: Path | None = None) -> int:
    """Elimina clips anteriores de un directo (cola + archivos) antes de rehacer la edición."""
    queue = load_queue()
    removed = 0
    kept = []
    for c in queue:
        if c.get("stream_id") == stream_id:
            for key in ("video_path", "cover_path", "srt_path"):
                raw = c.get(key)
                if raw:
                    p = Path(raw)
                    p.unlink(missing_ok=True)
                    if key == "video_path":
                        p.with_suffix(".json").unlink(missing_ok=True)
            removed += 1
        else:
            kept.append(c)
    save_queue(kept)
    if output_dir and output_dir.exists():
        for f in output_dir.glob("clip_*"):
            f.unlink(missing_ok=True)
    return removed


def resolve_source_path(target: dict) -> Path | None:
    """Encuentra el video fuente local de un clip (aunque en la cola esté guardada la URL de YouTube)."""
    import json as _json

    from .config import DOWNLOADS_DIR

    src = str(target.get("source_url") or "")
    if src and not src.startswith("http"):
        p = Path(src)
        if p.is_file():
            return p
    stream_id = str(target.get("stream_id") or "")
    if not stream_id or not DOWNLOADS_DIR.exists():
        return None
    for folder in sorted(DOWNLOADS_DIR.iterdir()):
        if not folder.is_dir():
            continue
        meta_file = folder / "metadata.json"
        vid = ""
        vpath = ""
        if meta_file.exists():
            try:
                m = _json.loads(meta_file.read_text(encoding="utf-8"))
                vid = str(m.get("id") or "")
                vpath = str(m.get("video_path") or "")
            except Exception:
                pass
        if vid == stream_id or folder.name == stream_id or folder.name.endswith("_" + stream_id) or stream_id.endswith(vid or "\0"):
            for cand in (Path(vpath) if vpath else None, folder / "source.mp4"):
                if cand and cand.is_file():
                    return cand
    return None


def save_clip_effects(clip_id: str, effects: dict, apply_layout_to_stream: bool = False) -> dict:
    """Guarda los efectos (zoom, énfasis, diseño streamer) de un clip en la cola."""
    from .effects import normalize_effects

    queue = load_queue()
    target = next((c for c in queue if c.get("clip_id") == clip_id), None)
    if not target:
        raise KeyError(f"Clip no encontrado: {clip_id}")
    dur = float(target.get("end", 0) or 0) - float(target.get("start", 0) or 0)
    fx = normalize_effects(effects, dur if dur > 0 else float(target.get("duration", 60) or 60))
    target["effects"] = fx
    target["updated_at"] = datetime.now().isoformat(timespec="seconds")
    if fx.get("cam") and fx.get("layout") != "normal":
        try:
            from .effects import save_streamer_cam

            save_streamer_cam(str(target.get("streamer_id") or ""), fx["cam"], source="manual")
        except Exception:
            pass
    if apply_layout_to_stream:
        for c in queue:
            if c is target or c.get("stream_id") != target.get("stream_id"):
                continue
            other = dict(c.get("effects") or {})
            other["layout"] = fx["layout"]
            other["cam"] = fx["cam"]
            c["effects"] = normalize_effects(other, float(c.get("duration", 60) or 60))
    save_queue(queue)
    return target


def reedit_clip_item(clip_id: str, settings: Settings) -> dict:
    """Re-renderiza un solo clip desde su video fuente con la configuración actual de editor.py."""
    from .clipper import ClipCandidate
    from .config import LOGS_DIR, RunLogger
    from .editor import render_vertical_clip

    queue = load_queue()
    target = next((c for c in queue if c.get("clip_id") == clip_id), None)
    if not target:
        raise KeyError(f"Clip no encontrado: {clip_id}")

    source_url = str(target.get("source_url") or "")
    source_path = resolve_source_path(target)
    if not source_path:
        raise FileNotFoundError(
            "No se encontró el directo descargado de este clip. Vuelve a descargarlo para poder re-editarlo."
        )

    vpath = Path(target.get("video_path", ""))
    out_dir = vpath.parent
    stem_num = 1
    try:
        stem_num = int(vpath.stem.split("_")[-1])
    except Exception:
        stem_num = 1

    clip = ClipCandidate(
        index=stem_num,
        start=float(target.get("start", 0.0)),
        end=float(target.get("end", 28.0)),
        duration=float(target.get("duration", 28.0)),
        score=float(target.get("score", 8.0)),
        peak_second=(float(target.get("start", 0.0)) + float(target.get("end", 28.0))) / 2.0,
        title=str(target.get("title", "")),
        description=str(target.get("description", "")),
        hashtags=list(target.get("hashtags", [])),
        intro_voice=str(target.get("intro_voice") or target.get("title") or ""),
        hook_style=str(target.get("hook_style") or "intriga"),
        debate_question=str(target.get("debate_question") or ""),
    )
    meta = {
        "id": target.get("stream_id", out_dir.name),
        "streamer_id": target.get("streamer_id", ""),
        "streamer_name": target.get("streamer_name", ""),
        "handle": target.get("handle", "@hoytambien"),
        "title": target.get("source_title", ""),
        "url": source_url,
        "effects": target.get("effects") or {},
        "campaign": target.get("campaign") or None,
    }
    logger = RunLogger(LOGS_DIR / "reedit.log")
    rendered = render_vertical_clip(source_path, clip, out_dir, meta, settings, logger)
    target["video_path"] = rendered["video_path"]
    target["cover_path"] = rendered["cover_path"]
    target["srt_path"] = rendered["srt_path"]
    target["hook_style"] = rendered.get("hook_style", target.get("hook_style", "intriga"))
    target["debate_question"] = rendered.get("debate_question", target.get("debate_question", ""))
    target["copyright_check"] = rendered.get("copyright_check") or {}
    target["updated_at"] = datetime.now().isoformat(timespec="seconds")
    save_queue(queue)
    return target


def update_clip_status(clip_id: str, action: str, settings: Settings) -> dict:
    """Aplica una acción desde el panel: aprobar, descartar, restaurar, publicar, eliminar, re_editar, marcar_subido."""
    action = action.strip().lower()
    if action == "publicar":
        return publish_clip_item(clip_id, settings)
    if action == "eliminar":
        return delete_clip_item(clip_id)
    if action == "re_editar":
        return reedit_clip_item(clip_id, settings)
    if action == "nueva_miniatura":
        from .editor import generate_expressive_cover

        queue = load_queue()
        target = next((c for c in queue if c.get("clip_id") == clip_id), None)
        if not target:
            raise KeyError(f"Clip no encontrado: {clip_id}")
        vpath = Path(str(target.get("video_path") or ""))
        if not vpath.exists():
            raise FileNotFoundError("No se encontró el archivo de video del clip.")
        cpath = Path(str(target.get("cover_path") or vpath.with_name(vpath.stem + "_portada.jpg")))
        ok = generate_expressive_cover(vpath, str(target.get("title") or ""), cpath)
        if not ok:
            raise RuntimeError("No se pudo regenerar la miniatura.")
        target["cover_path"] = str(cpath)
        target["updated_at"] = datetime.now().isoformat(timespec="seconds")
        save_queue(queue)
        return target
    if action == "revisar_audio":
        from .copyright_check import analyze_audio_copyright_risk

        queue = load_queue()
        target = next((c for c in queue if c.get("clip_id") == clip_id), None)
        if not target:
            raise KeyError(f"Clip no encontrado: {clip_id}")
        vpath = Path(str(target.get("video_path") or ""))
        spath = Path(str(target.get("srt_path") or "")) if target.get("srt_path") else None
        target["copyright_check"] = analyze_audio_copyright_risk(vpath, spath)
        target["updated_at"] = datetime.now().isoformat(timespec="seconds")
        save_queue(queue)
        return target
    if action == "registrado_campana":
        queue = load_queue()
        target = next((c for c in queue if c.get("clip_id") == clip_id), None)
        if not target:
            raise KeyError(f"Clip no encontrado: {clip_id}")
        target["campaign_submitted"] = True
        target["campaign_submitted_at"] = datetime.now().isoformat(timespec="seconds")
        save_queue(queue)
        return target

    mapping = {
        "aprobar": "aprobado",
        "descartar": "descartado",
        "restaurar": "pendiente_revision",
        "programar": "programado",
        "marcar_subido": "publicado",
    }
    if action not in mapping:
        raise ValueError(f"Acción no válida: {action}")

    queue = load_queue()
    target = next((c for c in queue if c.get("clip_id") == clip_id), None)
    if not target:
        raise KeyError(f"Clip no encontrado: {clip_id}")

    target["status"] = mapping[action]
    target["updated_at"] = datetime.now().isoformat(timespec="seconds")
    save_queue(queue)
    return target
