"""Campañas de Content Rewards: radar de campañas, filtro según lo que buscamos y estado local.

Usa la lista pública de campañas (la misma que muestra contentrewards.com/c/discover).
El material de cada campaña (videos, Drive) solo se ve al unirse, así que el enlace del
material lo pega el usuario (o Claude) en el panel antes de hacer los clips.

Reglas de Content Rewards que respetamos:
- Cada clip se registra en UNA sola campaña y dentro de los 30 minutos después de publicarlo.
- Nada se publica sin aprobación manual en el panel.
- Sin vistas artificiales; los clips se suben a cuentas propias.
"""
from __future__ import annotations

import json
import math
import re
import urllib.request
from datetime import datetime
from pathlib import Path

from .config import LOGS_DIR

API = "https://contentrewards.com/api/campaign/campaigns"
SITE = "https://contentrewards.com/c/campaigns"
UA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131 Safari/537.36"

CACHE = LOGS_DIR / "campanas.json"
STATE = LOGS_DIR / "campanas_estado.json"

# Lo que pidió el usuario: podcasts/entrevistas, gaming/streamers y las que mejor pagan
INTERES = {
    "gaming": ("gaming", "roblox", "gta", "fortnite", "minecraft", "streamer", "twitch", "kick", "call of duty", "valorant"),
    "podcast": ("podcast", "interview", "entrevista", "episode", "episodio", "talk show", "debate"),
}
CATEGORIAS_OK = {"gaming", "roblox", "entertainment", "news-politics", "personal-brand", "business",
                 "sports", "technology", "app", "finance", "lifestyle", "education", "movies-tv"}
CATEGORIAS_NO = {"music", "gambling", "adult", "dating"}
PLATAFORMAS_NUESTRAS = {"youtube", "tiktok", "instagram"}


def _get_json(url: str, timeout: int = 30) -> dict:
    req = urllib.request.Request(url, headers={"User-Agent": UA, "Accept": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def fetch_all_campaigns(max_pages: int = 40) -> list[dict]:
    """Todas las campañas públicas activas (paginadas de 20 en 20)."""
    out: list[dict] = []
    cursor = None
    for _ in range(max_pages):
        url = API + "/discover" + (f"?cursor={urllib.parse.quote(cursor)}" if cursor else "")
        data = _get_json(url)
        items = data.get("data") or []
        out.extend(items)
        cursor = (data.get("pagination") or {}).get("nextCursor")
        if not cursor or not items:
            break
    return out


def required_hashtags(text: str) -> list[str]:
    tags = re.findall(r"#[A-Za-z0-9_]{2,40}", text or "")
    seen: list[str] = []
    for t in tags:
        if t.lower() not in [s.lower() for s in seen]:
            seen.append(t)
    return seen[:6]


def _summary(c: dict) -> dict:
    metrics = c.get("metrics") or {}
    budget = int(c.get("budgetCents") or 0)
    spent = int(metrics.get("budgetSpentCents") or 0)
    left = max(0, budget - spent) / 100.0
    cats = [x.get("id", "") for x in c.get("categories") or []]
    plats = [p.lower() for p in c.get("platforms") or []]
    rates = {}
    for p in c.get("payouts") or []:
        if p.get("payoutType") == "cpm" and p.get("platform"):
            rates[p["platform"]] = (p.get("rateCents") or 0) / 100.0
    text = f"{c.get('name', '')} {c.get('description', '')}".lower()
    tipos = [k for k, words in INTERES.items() if any(w in text for w in words)]
    if any(x in cats for x in ("gaming", "roblox")) and "gaming" not in tipos:
        tipos.append("gaming")
    return {
        "id": c.get("id"),
        "nombre": c.get("name", ""),
        "marca": c.get("organizationName", ""),
        "descripcion": c.get("description", ""),
        "categorias": cats,
        "plataformas": plats,
        "pago_tipo": c.get("payoutType", ""),
        "cpm_max": (c.get("cpmMaxRateCents") or 0) / 100.0,
        "cpm_min": (c.get("cpmMinRateCents") or 0) / 100.0,
        "cpm_por_plataforma": rates,
        "pago_por_pais": bool(c.get("geoPriced")),
        "presupuesto": budget / 100.0,
        "presupuesto_restante": round(left, 2),
        "clippers": int(metrics.get("creatorCount") or 0),
        "clips_aprobados": int(metrics.get("approvedSubmissionCount") or 0),
        "vistas": int(metrics.get("totalViews") or 0),
        "requiere_solicitud": bool(c.get("requiresApplication")),
        "privada": bool(c.get("private")),
        "estado": c.get("status", ""),
        "lanzada": c.get("launchDate") or c.get("createdAt") or "",
        "hashtags": required_hashtags(c.get("description", "")),
        "tipos": tipos,
        "url": f"{SITE}/{c.get('id')}",
    }


def score_campaign(s: dict) -> float:
    """Puntaje: pago × presupuesto disponible, con extra por podcasts/gaming y por pagar YouTube."""
    cpm = s["cpm_max"] or 0.0
    left = s["presupuesto_restante"]
    score = cpm * math.log10(max(10.0, left))
    if s["tipos"]:
        score *= 1.35
    if "youtube" in s["plataformas"]:
        score *= 1.25  # hoy solo podemos subir en automático a YouTube
    # Mucha competencia por poco presupuesto = menos para nosotros
    if s["clippers"] and left / max(1, s["clippers"]) < 25:
        score *= 0.7
    return round(score, 3)


def filter_campaigns(items: list[dict]) -> list[dict]:
    keep: list[dict] = []
    for raw in items:
        s = _summary(raw)
        if s["estado"] != "active" or s["privada"] or s["requiere_solicitud"]:
            continue
        if s["pago_tipo"] not in {"cpm", "pool", ""}:
            continue
        if set(s["categorias"]) & CATEGORIAS_NO:
            continue
        if not (set(s["plataformas"]) & PLATAFORMAS_NUESTRAS):
            continue
        if s["presupuesto_restante"] < 150:
            continue
        if s["cpm_max"] > 15:
            continue  # pagos irreales suelen ser campañas UGC o mal configuradas
        if re.search(r"\bugc\b", f"{s['nombre']} {s['descripcion']}", re.I):
            continue  # UGC = grabarte tú mismo, no es clipping
        interesa = bool(s["tipos"]) or s["cpm_max"] >= 2.0
        if not interesa:
            continue
        s["puntaje"] = score_campaign(s)
        keep.append(s)
    keep.sort(key=lambda x: x["puntaje"], reverse=True)
    return keep


def _content_types(campaign_id: str) -> list[str]:
    try:
        raw = _get_json(f"{API}/{campaign_id}", timeout=20).get("data") or {}
        types = ((raw.get("configuration") or {}).get("content") or {}).get("contentTypes") or []
        return [t.get("id", "") for t in types]
    except Exception:
        return []


def refresh_campaigns() -> dict:
    items = fetch_all_campaigns()
    prelim = filter_campaigns(items)
    chosen: list[dict] = []
    for s in prelim[:120]:
        types = _content_types(s["id"])
        s["tipo_contenido"] = types
        if types and "clipping" not in types:
            continue  # solo campañas de clipping (cortar videos), no UGC
        chosen.append(s)
    data = {
        "actualizado": datetime.now().isoformat(timespec="seconds"),
        "total_publicas": len(items),
        "campanas": chosen[:60],
    }
    LOGS_DIR.mkdir(parents=True, exist_ok=True)
    CACHE.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
    return data


def load_campaigns() -> dict:
    try:
        return json.loads(CACHE.read_text(encoding="utf-8"))
    except Exception:
        return {"actualizado": "", "total_publicas": 0, "campanas": []}


def get_campaign(campaign_id: str) -> dict | None:
    for c in load_campaigns().get("campanas", []):
        if c.get("id") == campaign_id:
            return c
    try:
        raw = _get_json(f"{API}/{campaign_id}").get("data") or {}
        conf = raw.get("configuration") or {}
        raw.setdefault("organizationName", (raw.get("organization") or {}).get("name", ""))
        raw.setdefault("platforms", [p.get("platform") for p in conf.get("payoutModel") or [] if p.get("platform")])
        raw.setdefault("budgetCents", conf.get("budget") or 0)
        return _summary(raw)
    except Exception:
        return None


# --- Estado local por campaña (material, notas) ------------------------------

def load_state() -> dict:
    try:
        return json.loads(STATE.read_text(encoding="utf-8"))
    except Exception:
        return {}


def save_state(state: dict) -> None:
    LOGS_DIR.mkdir(parents=True, exist_ok=True)
    STATE.write_text(json.dumps(state, ensure_ascii=False, indent=2), encoding="utf-8")


def campaign_for_clips(campaign_id: str) -> dict | None:
    """Campaña + lo que guardamos localmente (brief completo, logo, texto obligatorio del caption)."""
    c = get_campaign(campaign_id)
    if not c:
        return None
    extra = load_state().get(campaign_id) or {}
    c = dict(c)
    for k in ("brief", "logo", "caption_extra", "material"):
        if extra.get(k):
            c[k] = extra[k]
    return c


def set_fields(campaign_id: str, **fields) -> dict:
    state = load_state()
    item = state.setdefault(campaign_id, {})
    item.update({k: v for k, v in fields.items() if v is not None})
    item["actualizado"] = datetime.now().isoformat(timespec="seconds")
    save_state(state)
    return item


def set_material(campaign_id: str, url: str) -> dict:
    state = load_state()
    item = state.setdefault(campaign_id, {})
    item["material"] = url.strip()
    item["actualizado"] = datetime.now().isoformat(timespec="seconds")
    save_state(state)
    return item


def campaigns_tracker(queue: list[dict], community_videos: list[dict] | None = None) -> dict:
    """Cruza clips de campaña con vistas reales y calcula urgencia de registro (30 min) e ingresos estimados."""
    if community_videos is None:
        cache_p = LOGS_DIR / "comunidad_cache.json"
        if cache_p.exists():
            try:
                community_videos = json.loads(cache_p.read_text(encoding="utf-8")).get("videos") or []
            except Exception:
                community_videos = []
        else:
            community_videos = []

    views_by_clip: dict[str, int] = {}
    views_by_vid: dict[str, int] = {}
    for v in community_videos:
        cid = str(v.get("clip_id") or "")
        vid = str(v.get("id") or "")
        vw = int(v.get("views") or 0)
        if cid:
            views_by_clip[cid] = views_by_clip.get(cid, 0) + vw
        if vid:
            views_by_vid[vid] = views_by_vid.get(vid, 0) + vw

    now = datetime.now()
    items = []
    urgentes = 0
    vencidos = 0
    registrados = 0
    total_views = 0
    est_usd_total = 0.0

    for c in queue:
        camp = c.get("campaign") or None
        if not camp:
            continue
        clip_id = str(c.get("clip_id") or "")
        logs = c.get("publish_log") or []
        pub_url = ""
        for plat in ("youtube", "tiktok", "facebook"):
            found = next((l for l in reversed(logs) if l.get("platform") == plat and l.get("ok") and l.get("url")), None)
            if found:
                pub_url = str(found["url"])
                break

        views = views_by_clip.get(clip_id, 0)
        if views == 0:
            for l in logs:
                lid = str(l.get("id") or "")
                if lid and lid in views_by_vid:
                    views += views_by_vid[lid]

        cpm = float(camp.get("cpm_max") or camp.get("cpm_min") or 0.0)
        est_usd = round((views / 1000.0) * cpm, 4) if views > 0 and cpm > 0 else 0.0
        submitted = bool(c.get("campaign_submitted"))
        deadline_raw = str(c.get("campaign_submit_before") or "")
        remaining_s: int | None = None

        if submitted:
            urgencia = "registrado"
            registrados += 1
        elif deadline_raw:
            try:
                dl = datetime.fromisoformat(deadline_raw)
                remaining_s = int((dl - now).total_seconds())
            except ValueError:
                remaining_s = None
            if remaining_s is not None and remaining_s >= 0:
                urgencia = "urgente"
                urgentes += 1
            else:
                urgencia = "vencido"
                vencidos += 1
        else:
            urgencia = "sin_publicar"

        total_views += views
        est_usd_total += est_usd
        items.append({
            "clip_id": clip_id,
            "title": str(c.get("title") or clip_id),
            "campaign_id": str(camp.get("id") or ""),
            "campaign_name": str(camp.get("nombre") or "Campaña"),
            "campaign_url": str(camp.get("url") or ""),
            "marca": str(camp.get("marca") or ""),
            "status": str(c.get("status") or ""),
            "published_url": pub_url,
            "campaign_submitted": submitted,
            "campaign_submit_before": deadline_raw,
            "remaining_seconds": remaining_s,
            "urgencia": urgencia,
            "views": views,
            "cpm": round(cpm, 2),
            "est_usd": round(est_usd, 2),
        })

    order = {"urgente": 0, "vencido": 1, "sin_publicar": 2, "registrado": 3}
    items.sort(key=lambda x: (order.get(x["urgencia"], 9), x["remaining_seconds"] if x["remaining_seconds"] is not None else 999999, -x["views"]))
    return {
        "summary": {
            "total_clips": len(items),
            "urgentes": urgentes,
            "vencidos": vencidos,
            "registrados": registrados,
            "total_views": total_views,
            "est_usd_total": round(est_usd_total, 2),
        },
        "items": items,
    }


import urllib.parse  # noqa: E402  (usado en fetch_all_campaigns)
