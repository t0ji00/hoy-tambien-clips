"""Módulo de Comunidad para Hoy También Clips.

Obtiene métricas reales (vistas, likes, comentarios) y genera recomendaciones
a partir de los canales conectados EXCLUSIVAMENTE en hoy-tambien-clips:
  - Facebook Reels (Meta Graph API v27.0)
  - YouTube Shorts (YouTube Data API v3)
  - TikTok (solo conteo de publicaciones locales vía Buffer)

Nunca imprime ni devuelve tokens, claves ni rutas sensibles.
"""
from __future__ import annotations

import json
import re
import threading
import time
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from pathlib import Path

from . import conexiones, facebook, tiktok, youtube
from .clipper import HOOK_STYLE_LABELS, classify_hook_style
from .config import LOGS_DIR, Settings, load_queue
from .horario import analyze_peak_hours
from .llm import agy_available, ask_agy_json, ask_claude_json, ask_gemini_json, claude_available, gemini_available
from .publisher import resolve_source_path, youtube_blocked_until

CACHE_FILE = LOGS_DIR / "comunidad_cache.json"
CACHE_TTL_SECONDS = 300
_LOCK = threading.Lock()

_QUESTION_RE = re.compile(
    r"(\?|¿|\b(quien|quién|como|cómo|cual|cuál|donde|dónde|cuando|cuándo|"
    r"parte\s*2|segunda\s*parte|nombre|stream|canal|link|de\s+donde|de\s+dónde|"
    r"quienes|quiénes|pasa\s+el|cual\s+es|cuál\s+es)\b)",
    re.IGNORECASE,
)


def _atomic_write_json(path: Path, data: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
    tmp.replace(path)


def _load_cache() -> dict | None:
    if not CACHE_FILE.exists():
        return None
    try:
        data = json.loads(CACHE_FILE.read_text(encoding="utf-8"))
        ts = float(data.get("_cached_at_ts") or 0)
        if time.time() - ts <= CACHE_TTL_SECONDS:
            return data
    except Exception:
        return None
    return None


def _parse_iso_duration(iso_str: str) -> float:
    """Convierte duración ISO 8601 de YouTube (ej. PT1M12S) a segundos."""
    if not iso_str:
        return 0.0
    m = re.match(r"^PT(?:(\d+)H)?(?:(\d+)M)?(?:(\d+)S)?$", iso_str)
    if not m:
        return 0.0
    h, mins, secs = (int(x or 0) for x in m.groups())
    return float(h * 3600 + mins * 60 + secs)


def _extract_yt_id(url: str) -> str:
    if not url:
        return ""
    m = re.search(r"(?:shorts/|youtu\.be/|[?&]v=)([A-Za-z0-9_-]{8,15})", url)
    return m.group(1) if m else ""


def _extract_fb_id(url: str) -> str:
    if not url:
        return ""
    m = re.search(r"(?:reel/|videos/|/posts/|\b)(\d{10,22})", url)
    return m.group(1) if m else ""


def _fb_get_fast(path: str, token: str, timeout: int = 15, **params) -> dict:
    """GET contra Graph API con timeout corto para evitar bloqueos."""
    params["access_token"] = token
    url = f"{facebook.GRAPH_BASE}/{path}?{urllib.parse.urlencode(params)}"
    return facebook._http_json(urllib.request.Request(url), timeout=timeout)


def _normalize_ts(raw: str) -> str:
    """Normaliza fecha ISO a formato comparable UTC ISO-8601."""
    if not raw:
        return ""
    s = str(raw).strip()
    if s.endswith("+0000"):
        s = s[:-5] + "+00:00"
    elif re.search(r"[+-]\d{4}$", s):
        s = s[:-2] + ":" + s[-2:]
    try:
        dt = datetime.fromisoformat(s.replace("Z", "+00:00"))
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        return dt.astimezone(timezone.utc).isoformat(timespec="seconds")
    except Exception:
        return s


def _build_local_maps(queue: list[dict]) -> tuple[dict[str, dict], dict[str, dict], list[tuple[str, str]], int]:
    """Indexa publicaciones live por platform/video_id desde logs/cola.json."""
    fb_map: dict[str, dict] = {}
    yt_map: dict[str, dict] = {}
    yt_recent: list[tuple[str, str]] = []
    tiktok_clips: set[str] = set()

    for clip in queue:
        cid = str(clip.get("clip_id") or "")
        for entry in clip.get("publish_log") or []:
            if not entry.get("ok") or entry.get("mode") != "live":
                continue
            plat = str(entry.get("platform") or "").lower()
            at = str(entry.get("at") or "")
            raw_id = str(entry.get("id") or "").strip()
            url = str(entry.get("url") or "").strip()

            if plat == "youtube":
                vid = raw_id or _extract_yt_id(url)
                if vid:
                    yt_map[vid] = clip
                    yt_recent.append((at, vid))
            elif plat == "facebook":
                vid = raw_id or _extract_fb_id(url)
                if vid:
                    fb_map[vid] = clip
            elif plat == "tiktok" and cid:
                tiktok_clips.add(cid)

    yt_recent.sort(key=lambda x: x[0], reverse=True)
    return fb_map, yt_map, yt_recent, len(tiktok_clips)


def _safe_int(val) -> int:
    try:
        return int(float(val or 0))
    except (TypeError, ValueError):
        return 0


def _fetch_youtube(
    yt_map: dict[str, dict],
    yt_recent: list[tuple[str, str]],
) -> tuple[dict, list[dict], list[dict]]:
    status = youtube.get_youtube_status()
    info = {
        "connected": bool(status.get("connected")),
        "name": status.get("channel_name") or "YouTube",
        "channel_id": status.get("channel_id") or "",
        "subscribers": 0,
        "channel_views": 0,
        "total_videos": 0,
        "videos_count": 0,
        "comments_count": 0,
        "error": "",
    }
    if not info["connected"]:
        return info, [], []

    try:
        from googleapiclient.discovery import build

        creds = youtube._load_credentials(interactive=False)
        yt = build("youtube", "v3", credentials=creds, cache_discovery=False)

        ch_resp = yt.channels().list(part="snippet,statistics,contentDetails", mine=True).execute()
        ch_items = ch_resp.get("items") or []
        if not ch_items:
            info["error"] = "La cuenta conectada no tiene un canal de YouTube activo."
            return info, [], []

        ch = ch_items[0]
        channel_id = str(ch.get("id") or "")
        snippet = ch.get("snippet") or {}
        stats = ch.get("statistics") or {}
        uploads_id = (
            ((ch.get("contentDetails") or {}).get("relatedPlaylists") or {}).get("uploads") or ""
        )

        info["channel_id"] = channel_id
        info["name"] = str(snippet.get("title") or info["name"])
        info["subscribers"] = _safe_int(stats.get("subscriberCount"))
        info["channel_views"] = _safe_int(stats.get("viewCount"))
        info["total_videos"] = _safe_int(stats.get("videoCount"))

        # Reúne hasta 100 IDs únicos: primero los más recientes de cola.json, luego uploads del canal
        ids: list[str] = []
        seen: set[str] = set()
        for _, vid in yt_recent:
            if vid and vid not in seen:
                seen.add(vid)
                ids.append(vid)
            if len(ids) >= 100:
                break

        if uploads_id and len(ids) < 100:
            try:
                pl_resp = yt.playlistItems().list(
                    part="contentDetails",
                    playlistId=uploads_id,
                    maxResults=25,
                ).execute()
                for item in pl_resp.get("items") or []:
                    vid = str(((item.get("contentDetails") or {}).get("videoId")) or "").strip()
                    if vid and vid not in seen:
                        seen.add(vid)
                        ids.append(vid)
                    if len(ids) >= 100:
                        break
            except Exception:
                pass

        videos: list[dict] = []
        video_lookup: dict[str, dict] = {}
        for i in range(0, len(ids), 50):
            chunk = ids[i : i + 50]
            v_resp = yt.videos().list(
                part="snippet,statistics,contentDetails",
                id=",".join(chunk),
            ).execute()
            for item in v_resp.get("items") or []:
                vid = str(item.get("id") or "")
                vs = item.get("snippet") or {}
                vst = item.get("statistics") or {}
                vcd = item.get("contentDetails") or {}
                clip = yt_map.get(vid) or {}
                views = _safe_int(vst.get("viewCount"))
                likes = _safe_int(vst.get("likeCount"))
                comments_n = _safe_int(vst.get("commentCount"))
                dur = float(clip.get("duration") or 0) or _parse_iso_duration(str(vcd.get("duration") or ""))
                thumbs = vs.get("thumbnails") or {}
                thumb = (
                    (thumbs.get("medium") or thumbs.get("default") or thumbs.get("high") or {}).get("url")
                    or ""
                )
                title_str = str(clip.get("title") or vs.get("title") or vid)
                can_p2 = bool(clip and (resolve_source_path(clip) or str(clip.get("source_url") or "").startswith("http")))
                row = {
                    "platform": "youtube",
                    "id": vid,
                    "clip_id": str(clip.get("clip_id") or ""),
                    "stream_id": str(clip.get("stream_id") or ""),
                    "title": title_str,
                    "hook_style": str(clip.get("hook_style") or classify_hook_style(title_str)),
                    "can_part2": can_p2,
                    "streamer_name": str(clip.get("streamer_name") or "").strip(),
                    "duration": round(dur, 1),
                    "score": clip.get("score"),
                    "views": views,
                    "likes": likes,
                    "comments": comments_n,
                    "engagement_pct": round(100.0 * (likes + comments_n) / views, 2) if views > 0 else 0.0,
                    "published_at": _normalize_ts(str(vs.get("publishedAt") or "")),
                    "url": f"https://youtube.com/shorts/{vid}",
                    "thumbnail": thumb,
                }
                videos.append(row)
                video_lookup[vid] = row

        # Comentarios recientes del canal (con fallback por video)
        comments: list[dict] = []
        seen_cids: set[str] = set()
        raw_threads: list[dict] = []
        try:
            c_resp = yt.commentThreads().list(
                part="snippet",
                allThreadsRelatedToChannelId=channel_id,
                maxResults=40,
                order="time",
                textFormat="plainText",
            ).execute()
            raw_threads = c_resp.get("items") or []
        except Exception:
            vids_with_comments = [
                v["id"]
                for v in sorted(videos, key=lambda x: x["published_at"], reverse=True)
                if v["comments"] > 0
            ][:8]
            for vid in vids_with_comments:
                try:
                    c_resp = yt.commentThreads().list(
                        part="snippet",
                        videoId=vid,
                        maxResults=10,
                        order="time",
                        textFormat="plainText",
                    ).execute()
                    raw_threads.extend(c_resp.get("items") or [])
                except Exception:
                    continue

        for thr in raw_threads:
            ts = thr.get("snippet") or {}
            top = (ts.get("topLevelComment") or {}).get("snippet") or {}
            cid = str(((ts.get("topLevelComment") or {}).get("id")) or thr.get("id") or "")
            if not cid or cid in seen_cids:
                continue
            seen_cids.add(cid)
            vid = str(ts.get("videoId") or top.get("videoId") or "")
            text = str(top.get("textDisplay") or top.get("textOriginal") or "").strip()
            if not text:
                continue
            vinfo = video_lookup.get(vid) or {}
            comments.append({
                "id": cid,
                "platform": "youtube",
                "author": str(top.get("authorDisplayName") or "Usuario de YouTube"),
                "text": text,
                "likes": _safe_int(top.get("likeCount")),
                "reply_count": _safe_int(ts.get("totalReplyCount")),
                "created_at": _normalize_ts(str(top.get("publishedAt") or "")),
                "video_id": vid,
                "video_title": str(vinfo.get("title") or "Short de YouTube"),
                "streamer_name": str(vinfo.get("streamer_name") or ""),
                "url": f"https://www.youtube.com/watch?v={vid}&lc={cid}" if vid else "",
                "is_question": bool(_QUESTION_RE.search(text)),
            })

        info["videos_count"] = len(videos)
        info["comments_count"] = len(comments)
        return info, videos, comments
    except Exception as exc:
        info["error"] = f"YouTube no respondió: {str(exc)[:220]}"
        return info, [], []


def _extract_fb_insight_views(vid: str, token: str) -> int:
    """Intenta leer vistas de un video/reel individual en Facebook Graph."""
    for metric in ("fb_reels_total_plays", "total_video_views"):
        try:
            res = _fb_get_fast(f"{vid}/video_insights", token, timeout=8, metric=metric)
            for item in res.get("data") or []:
                vals = item.get("values") or []
                if vals and vals[0].get("value") is not None:
                    return _safe_int(vals[0].get("value"))
        except Exception:
            continue
    return 0


def _fetch_fb_videos_with_fallback(page_id: str, token: str) -> tuple[list[dict], bool]:
    """Consulta /{page_id}/videos (y fallback /video_reels) tolerando campos rechazados por Graph v27.0."""
    field_variants = [
        "id,title,description,created_time,permalink_url,length,views,likes.summary(true).limit(0),comments.summary(true).limit(6){id,from,message,created_time,like_count}",
        "id,title,description,created_time,permalink_url,length,likes.summary(true).limit(0),comments.summary(true).limit(6){id,from,message,created_time,like_count}",
        "id,title,description,created_time,permalink_url,length,likes.summary(true).limit(0),comments.summary(true).limit(6){id,message,created_time,like_count}",
        "id,title,description,created_time,permalink_url,length",
    ]
    used_views_field = False
    last_err: Exception | None = None
    for idx, fields in enumerate(field_variants):
        try:
            resp = _fb_get_fast(f"{page_id}/videos", token, timeout=20, fields=fields, limit=30)
            data = resp.get("data") or []
            if data:
                used_views_field = idx == 0
                return data, used_views_field
            break
        except Exception as exc:
            last_err = exc
            continue

    # Fallback a /video_reels si /videos vino vacío o falló
    reel_variants = [
        "id,description,created_time,permalink_url,length,likes.summary(true).limit(0),comments.summary(true).limit(6){id,from,message,created_time,like_count}",
        "id,description,created_time,permalink_url,length,likes.summary(true).limit(0),comments.summary(true).limit(6){id,message,created_time,like_count}",
        "id,description,created_time,permalink_url,length",
    ]
    for fields in reel_variants:
        try:
            resp = _fb_get_fast(f"{page_id}/video_reels", token, timeout=20, fields=fields, limit=30)
            data = resp.get("data") or []
            if data:
                return data, False
            return [], False
        except Exception as exc:
            last_err = exc
            continue

    if last_err:
        raise last_err
    return [], False


def _fetch_facebook(fb_map: dict[str, dict]) -> tuple[dict, list[dict], list[dict]]:
    page_id, token, _ = facebook.resolve_facebook_credentials()
    info = {
        "connected": bool(page_id and token),
        "name": "Facebook",
        "followers": 0,
        "fans": 0,
        "videos_count": 0,
        "comments_count": 0,
        "error": "",
    }
    if not info["connected"]:
        return info, [], []

    try:
        page = _fb_get_fast(page_id, token, timeout=15, fields="name,followers_count,fan_count")
        info["name"] = str(page.get("name") or "Hoy También")
        info["followers"] = _safe_int(page.get("followers_count") or page.get("fan_count"))
        info["fans"] = _safe_int(page.get("fan_count"))
    except Exception as exc:
        info["error"] = f"Facebook no respondió: {str(exc)[:220]}"
        return info, [], []

    try:
        raw_videos, has_views_field = _fetch_fb_videos_with_fallback(page_id, token)
    except Exception as exc:
        info["error"] = f"No se pudieron leer los Reels de Facebook: {str(exc)[:220]}"
        return info, [], []

    videos: list[dict] = []
    comments: list[dict] = []
    seen_cids: set[str] = set()
    insight_fetches = 0

    for item in raw_videos:
        vid = str(item.get("id") or "")
        if not vid:
            continue
        clip = fb_map.get(vid) or {}
        permalink = str(item.get("permalink_url") or "").strip()
        if permalink.startswith("/"):
            permalink = "https://www.facebook.com" + permalink
        elif not permalink:
            permalink = f"https://www.facebook.com/reel/{vid}"

        views = _safe_int(item.get("views")) if has_views_field else 0
        if views == 0 and insight_fetches < 12:
            views = _extract_fb_insight_views(vid, token)
            insight_fetches += 1

        likes_obj = item.get("likes") or {}
        likes = _safe_int((likes_obj.get("summary") or {}).get("total_count"))
        comments_obj = item.get("comments") or {}
        comments_total = _safe_int((comments_obj.get("summary") or {}).get("total_count"))
        comment_items = comments_obj.get("data") or []
        if comments_total == 0 and comment_items:
            comments_total = len(comment_items)

        raw_desc = str(item.get("title") or item.get("description") or "").strip()
        first_line = raw_desc.splitlines()[0].strip()[:120] if raw_desc else f"Reel {vid}"
        title = str(clip.get("title") or first_line)
        dur = float(clip.get("duration") or item.get("length") or 0)
        streamer_name = str(clip.get("streamer_name") or "").strip()

        can_p2 = bool(clip and (resolve_source_path(clip) or str(clip.get("source_url") or "").startswith("http")))
        videos.append({
            "platform": "facebook",
            "id": vid,
            "clip_id": str(clip.get("clip_id") or ""),
            "stream_id": str(clip.get("stream_id") or ""),
            "title": title,
            "hook_style": str(clip.get("hook_style") or classify_hook_style(title)),
            "can_part2": can_p2,
            "streamer_name": streamer_name,
            "duration": round(dur, 1),
            "score": clip.get("score"),
            "views": views,
            "likes": likes,
            "comments": comments_total,
            "engagement_pct": round(100.0 * (likes + comments_total) / views, 2) if views > 0 else 0.0,
            "published_at": _normalize_ts(str(item.get("created_time") or "")),
            "url": permalink,
            "thumbnail": "",
        })

        for c in comment_items:
            cid = str(c.get("id") or "")
            text = str(c.get("message") or "").strip()
            if not cid or cid in seen_cids or not text:
                continue
            seen_cids.add(cid)
            author = str((c.get("from") or {}).get("name") or "Usuario de Facebook")
            comments.append({
                "id": cid,
                "platform": "facebook",
                "author": author,
                "text": text,
                "likes": _safe_int(c.get("like_count")),
                "reply_count": 0,
                "created_at": _normalize_ts(str(c.get("created_time") or "")),
                "video_id": vid,
                "video_title": title,
                "streamer_name": streamer_name,
                "url": permalink,
                "is_question": bool(_QUESTION_RE.search(text)),
            })

    info["videos_count"] = len(videos)
    info["comments_count"] = len(comments)
    return info, videos, comments


def _aggregate_streamers(videos: list[dict]) -> list[dict]:
    groups: dict[str, dict] = {}
    for v in videos:
        name = (v.get("streamer_name") or "").strip() or "Sin streamer"
        g = groups.setdefault(
            name,
            {
                "streamer_name": name,
                "clips": 0,
                "views": 0,
                "likes": 0,
                "comments": 0,
                "best_views": 0,
                "platforms": set(),
            },
        )
        g["clips"] += 1
        g["views"] += v["views"]
        g["likes"] += v["likes"]
        g["comments"] += v["comments"]
        g["best_views"] = max(g["best_views"], v["views"])
        g["platforms"].add(v["platform"])

    out = []
    for g in groups.values():
        clips = g["clips"] or 1
        out.append({
            "streamer_name": g["streamer_name"],
            "clips": g["clips"],
            "views": g["views"],
            "avg_views": round(g["views"] / clips, 1),
            "likes": g["likes"],
            "comments": g["comments"],
            "best_views": g["best_views"],
            "platforms": sorted(g["platforms"]),
        })
    out.sort(key=lambda x: x["views"], reverse=True)
    return out


def _aggregate_hook_ab(videos: list[dict]) -> list[dict]:
    """Agrupa rendimiento promedio por estilo de gancho para pruebas A/B."""
    groups: dict[str, dict] = {}
    for v in videos:
        style = str(v.get("hook_style") or classify_hook_style(str(v.get("title") or "")))
        g = groups.setdefault(
            style,
            {
                "style": style,
                "label": HOOK_STYLE_LABELS.get(style, style.title()),
                "clips": 0,
                "views": 0,
                "likes": 0,
                "comments": 0,
            },
        )
        g["clips"] += 1
        g["views"] += int(v.get("views") or 0)
        g["likes"] += int(v.get("likes") or 0)
        g["comments"] += int(v.get("comments") or 0)

    out = []
    for g in groups.values():
        clips = g["clips"] or 1
        views = g["views"]
        out.append({
            "style": g["style"],
            "label": g["label"],
            "clips": g["clips"],
            "views": views,
            "avg_views": round(views / clips, 1),
            "likes": g["likes"],
            "engagement_pct": round(100.0 * (g["likes"] + g["comments"]) / views, 2) if views > 0 else 0.0,
            "winner": False,
        })
    out.sort(key=lambda x: (x["avg_views"], x["views"], x["clips"]), reverse=True)
    eligible = [x for x in out if x["clips"] >= 2 and x["views"] > 0]
    if eligible:
        eligible[0]["winner"] = True
    return out


def _fmt_avg(val: float) -> str:
    return f"{val:.1f}" if val < 10 else f"{int(round(val)):,}"


def _build_recommendations(
    queue: list[dict],
    videos: list[dict],
    streamers: list[dict],
    comments: list[dict],
    platforms: dict,
    hook_ab: list[dict] | None = None,
) -> list[dict]:
    recs: list[dict] = []

    # 1. Campañas pendientes de registrar (<30 min)
    pending_camps = [
        c for c in queue
        if c.get("campaign") and c.get("campaign_submit_before") and not c.get("campaign_submitted")
    ]
    if pending_camps:
        recs.append({
            "lvl": "alta",
            "title": f"{len(pending_camps)} clip(s) de campaña por registrar",
            "txt": "Tienes clips publicados asociados a campañas pagadas que todavía no se marcan como registrados. En Content Rewards suelen exigir registro en menos de 30 minutos.",
        })

    # 2. Conexiones / avisos / límite de YouTube
    try:
        blocked = youtube_blocked_until()
    except Exception:
        blocked = None
    if blocked:
        recs.append({
            "lvl": "media",
            "title": "Límite temporal de subidas en YouTube",
            "txt": f"YouTube pausó temporalmente las subidas nuevas. Se reintentará después de las {blocked.strftime('%I:%M %p del %d/%m')}.",
        })
    try:
        for cx in conexiones.summary():
            if cx.get("conectado") and cx.get("aviso") and cx.get("id") != "youtube":
                recs.append({
                    "lvl": "media",
                    "title": f"Revisa la conexión de {cx.get('nombre')}",
                    "txt": str(cx.get("aviso"))[:220],
                })
    except Exception:
        pass
    for key, label in (("facebook", "Facebook"), ("youtube", "YouTube")):
        err = (platforms.get(key) or {}).get("error")
        if err:
            recs.append({
                "lvl": "media",
                "title": f"Aviso al leer métricas de {label}",
                "txt": str(err)[:220],
            })

    # 3. Clips por revisar
    por_revisar = sum(1 for c in queue if c.get("status") == "pendiente_revision")
    if por_revisar:
        recs.append({
            "lvl": "media",
            "title": f"{por_revisar} clip(s) esperando revisión",
            "txt": "Ve a la pestaña Clips para aprobar, aplicar zoom/énfasis o descartar antes de que se acumulen.",
        })

    # 4. Análisis de rendimiento real
    total_views = sum(v["views"] for v in videos)
    avg_views = (total_views / len(videos)) if videos else 0.0

    if len(videos) >= 4 and avg_views > 0:
        # Streamer ganador
        winners = [
            s for s in streamers
            if s["streamer_name"] != "Sin streamer" and s["clips"] >= 2 and s["avg_views"] >= avg_views * 1.4
        ]
        if winners:
            top = max(winners, key=lambda s: s["avg_views"])
            ratio = top["avg_views"] / avg_views
            recs.append({
                "lvl": "ok",
                "title": f"{top['streamer_name']} está rindiendo {ratio:.1f}× arriba del promedio",
                "txt": f"Promedia {_fmt_avg(top['avg_views'])} vistas en {top['clips']} clip(s) (media del canal: {_fmt_avg(avg_views)}). Conviene priorizarlo en Streamers y Piloto automático.",
            })

        # Clip despuntando -> Parte 2
        breakout = next((v for v in videos if v["views"] >= max(150, avg_views * 2.0)), None)
        if not breakout:
            breakout = next((v for v in videos if v.get("can_part2") and v["views"] >= max(10, avg_views * 3.0)), None)
        if breakout:
            st = f" de {breakout['streamer_name']}" if breakout.get("streamer_name") else ""
            rec_item: dict = {
                "lvl": "ok",
                "title": "Oportunidad de Parte 2",
                "txt": f"«{breakout['title'][:70]}»{st} lleva {breakout['views']:,} vistas ({breakout['views'] / avg_views:.1f}× el promedio). Saca otros momentos de ese mismo directo.",
            }
            if breakout.get("can_part2") and breakout.get("clip_id"):
                rec_item["action"] = {"type": "parte2", "clip_id": breakout["clip_id"], "label": "⚡ Parte 2"}
            recs.append(rec_item)

        # Estilo de gancho ganador (A/B)
        eligible_ab = [h for h in (hook_ab or []) if h.get("clips", 0) >= 2 and h.get("avg_views", 0) > 0]
        if len(eligible_ab) >= 2:
            best_h, second_h = eligible_ab[0], eligible_ab[1]
            if best_h["avg_views"] >= second_h["avg_views"] * 1.3:
                recs.append({
                    "lvl": "ok",
                    "title": f"Gancho ganador A/B: {best_h['label']}",
                    "txt": f"Promedia {_fmt_avg(best_h['avg_views'])} vistas ({best_h['clips']} clips) frente a {_fmt_avg(second_h['avg_views'])} de «{second_h['label']}». La IA ya lo priorizará en próximos cortes.",
                })

        # Streamer con bajo rendimiento
        lagging = [
            s for s in streamers
            if s["streamer_name"] != "Sin streamer" and s["clips"] >= 3 and s["avg_views"] < avg_views * 0.4
        ]
        if lagging:
            low = min(lagging, key=lambda s: s["avg_views"])
            recs.append({
                "lvl": "baja",
                "title": f"Bajo alcance en clips de {low['streamer_name']}",
                "txt": f"Promedia {_fmt_avg(low['avg_views'])} vistas en {low['clips']} clip(s). Prueba cambiar el gancho de los primeros 2 segundos o pausarlo temporalmente.",
            })

    # 5. Duración óptima
    buckets: dict[str, list[int]] = {"<35 s": [], "35–55 s": [], ">55 s": []}
    for v in videos:
        d = v.get("duration") or 0
        if d <= 0:
            continue
        if d < 35:
            buckets["<35 s"].append(v["views"])
        elif d <= 55:
            buckets["35–55 s"].append(v["views"])
        else:
            buckets[">55 s"].append(v["views"])
    active_buckets = {k: vals for k, vals in buckets.items() if vals}
    if len(active_buckets) >= 2 and sum(len(x) for x in active_buckets.values()) >= 6:
        best_b, best_vals = max(active_buckets.items(), key=lambda kv: sum(kv[1]) / len(kv[1]))
        best_avg = sum(best_vals) / len(best_vals)
        if best_avg > 0:
            recs.append({
                "lvl": "ok",
                "title": f"Tu duración más fuerte es {best_b}",
                "txt": f"En esa franja promedias {_fmt_avg(best_avg)} vistas por clip ({len(best_vals)} medidos). Mantén la mayoría de los cortes ahí.",
            })

    # 6. Comentarios / preguntas de la audiencia
    questions = [c for c in comments if c.get("is_question")]
    if questions:
        recs.append({
            "lvl": "media",
            "title": f"{len(questions)} pregunta(s) de la audiencia sin filtrar",
            "txt": "Responder preguntas en los comentarios impulsa el alcance orgánico en Reels y Shorts. Filtra por «Solo preguntas» abajo para abrirlas directo.",
        })
    elif len(videos) >= 5 and total_views > 0 and len(comments) == 0:
        recs.append({
            "lvl": "baja",
            "title": "Aún no hay comentarios en tus clips recientes",
            "txt": "Termina el caption con una pregunta corta o polémica sana (ej. «¿Quién tuvo la razón aquí?») para activar el debate.",
        })

    if not recs:
        recs.append({
            "lvl": "ok",
            "title": "Todo se ve en orden",
            "txt": "Tus canales conectados respondieron bien y no hay alertas urgentes ahora mismo. Sigue midiendo tras tus próximas publicaciones.",
        })
    return recs


def fetch_community_data(force: bool = False) -> dict:
    """Devuelve métricas, rendimiento por clip/streamer, comentarios y recomendaciones."""
    with _LOCK:
        if not force:
            cached = _load_cache()
            if cached is not None:
                out = dict(cached)
                out.pop("_cached_at_ts", None)
                out["cached"] = True
                return out

        queue = load_queue()
        fb_map, yt_map, yt_recent, tiktok_published = _build_local_maps(queue)

        yt_info, yt_videos, yt_comments = _fetch_youtube(yt_map, yt_recent)
        fb_info, fb_videos, fb_comments = _fetch_facebook(fb_map)

        tt_status = {}
        try:
            tt_status = tiktok.status()
        except Exception:
            tt_status = {"conectado": False, "cuenta": "", "hoy": 0}

        platforms = {
            "facebook": fb_info,
            "youtube": yt_info,
            "tiktok": {
                "connected": bool(tt_status.get("conectado")),
                "name": str(tt_status.get("cuenta") or "TikTok"),
                "published_count": tiktok_published,
                "note": "Buffer no expone vistas ni comentarios de TikTok desde esta conexión.",
            },
        }

        videos = fb_videos + yt_videos
        videos.sort(key=lambda v: (v["views"], v["likes"], v["published_at"]), reverse=True)

        comments = fb_comments + yt_comments
        comments.sort(key=lambda c: c.get("created_at") or "", reverse=True)
        comments = comments[:60]

        streamers = _aggregate_streamers(videos)
        hook_ab = _aggregate_hook_ab(videos)
        peak_hours = analyze_peak_hours(videos)
        fb_views = sum(v["views"] for v in fb_videos)
        yt_views = sum(v["views"] for v in yt_videos)
        total_likes = sum(v["likes"] for v in videos)
        total_comments = sum(v["comments"] for v in videos)

        summary = {
            "fb_followers": fb_info["followers"],
            "yt_subscribers": yt_info["subscribers"],
            "yt_channel_views": yt_info["channel_views"],
            "total_views": fb_views + yt_views,
            "fb_views": fb_views,
            "yt_views": yt_views,
            "total_likes": total_likes,
            "total_comments": total_comments,
            "comments_loaded": len(comments),
            "clips_measured": len(videos),
            "tiktok_published": tiktok_published,
        }

        recs = _build_recommendations(queue, videos, streamers, comments, platforms, hook_ab=hook_ab)
        part2_candidate = next((v for v in videos if v.get("can_part2") and v.get("views", 0) > 0), None)
        payload = {
            "updated_at": datetime.now().isoformat(timespec="seconds"),
            "cached": False,
            "summary": summary,
            "platforms": platforms,
            "videos": videos,
            "streamers": streamers,
            "hook_ab": hook_ab,
            "peak_hours": peak_hours,
            "part2_candidate": part2_candidate,
            "comments": comments,
            "recommendations": recs,
            "_cached_at_ts": time.time(),
        }
        try:
            _atomic_write_json(CACHE_FILE, payload)
        except Exception:
            pass

        out = dict(payload)
        out.pop("_cached_at_ts", None)
        return out


def suggest_comment_replies(
    comment_text: str,
    video_title: str = "",
    streamer_name: str = "",
    platform: str = "facebook",
) -> dict:
    """Genera 2 respuestas breves con IA (o respaldo local) para responder un comentario."""
    clean_c = (comment_text or "").strip()
    if not clean_c:
        raise ValueError("El comentario está vacío.")

    fallback = {
        "source": "local",
        "replies": [
            {
                "tono": "Cercano",
                "texto": "¡Gracias por comentar! 🙌 ¿Te gustaría ver Parte 2 de ese momento?",
            },
            {
                "tono": "Debate",
                "texto": "Buen punto. ¿Y tú qué habrías hecho ahí en vivo? Te leo 👇",
            },
        ],
    }
    settings = Settings.load()
    if settings.llm_backend == "none":
        return fallback

    schema = {
        "type": "object",
        "properties": {
            "replies": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "tono": {"type": "string"},
                        "texto": {"type": "string"},
                    },
                    "required": ["tono", "texto"],
                },
            }
        },
        "required": ["replies"],
    }
    system = (
        "Eres community manager del canal de clips 'Hoy También'. "
        "Genera exactamente 2 respuestas cortas (máximo 18 palabras cada una), naturales, en español caribeño neutro, "
        "cercanas y que fomenten que la gente siga comentando. Sin insultos ni spam. "
        "La primera con tono 'Cercano' y la segunda con tono 'Debate'."
    )
    prompt = (
        f"Red: {platform}\n"
        f"Streamer: {streamer_name or 'N/A'}\n"
        f"Clip: {video_title or 'N/A'}\n"
        f"Comentario del espectador: {clean_c[:400]}\n\n"
        "Devuelve JSON con 'replies' (lista de 2 objetos con 'tono' y 'texto')."
    )
    try:
        if settings.llm_backend == "agy" and agy_available():
            out = ask_agy_json(settings, system=system, prompt=prompt, schema=schema, timeout=45)
        elif settings.llm_backend == "gemini" and gemini_available():
            out = ask_gemini_json(settings, system=system, prompt=prompt, timeout=45)
        elif settings.llm_backend == "claude_code" and claude_available():
            out = ask_claude_json(settings, system=system, prompt=prompt, schema=schema, timeout=45)
        else:
            return fallback
        items = [
            {"tono": str(x.get("tono") or "Sugerencia")[:20], "texto": str(x.get("texto") or "").strip()[:260]}
            for x in (out.get("replies") or [])
            if str(x.get("texto") or "").strip()
        ][:2]
        if not items:
            return fallback
        return {"source": settings.llm_backend, "replies": items}
    except Exception:
        return fallback


def reply_facebook_comment(comment_id: str, message: str) -> dict:
    """Publica una respuesta directa a un comentario de Facebook usando las credenciales locales."""
    cid = (comment_id or "").strip()
    msg = (message or "").strip()
    if not cid or not msg:
        raise ValueError("Falta el comentario o el texto de la respuesta.")
    _, token, _ = facebook.resolve_facebook_credentials()
    if not token:
        raise RuntimeError("Facebook no está conectado en Hoy También.")
    res = facebook._post(f"{cid}/comments", token, message=msg)
    return {"id": str(res.get("id") or ""), "ok": True}
