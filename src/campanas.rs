//! Campañas de Content Rewards: búsqueda, filtro y estado local.
//! Nada se publica solo: cada clip se registra en una sola campaña y dentro de los 30 minutos.
use crate::config::*;
use crate::util::*;
use crate::{http, publisher, re};
use anyhow::{Result, bail};
use chrono::Local;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;

const API: &str = "https://contentrewards.com/api/campaign/campaigns";
const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131 Safari/537.36";

/// Lo que buscamos: podcasts o entrevistas, juegos o streamers, y las que mejor pagan.
const INTERES: [(&str, &[&str]); 2] = [
    (
        "gaming",
        &["gaming", "roblox", "gta", "fortnite", "minecraft", "streamer", "twitch", "kick", "call of duty", "valorant"],
    ),
    ("podcast", &["podcast", "interview", "entrevista", "episode", "episodio", "talk show", "debate"]),
];
const CATEGORIAS_NO: [&str; 4] = ["music", "gambling", "adult", "dating"];
const PLATAFORMAS: [&str; 3] = ["youtube", "tiktok", "instagram"];

fn cache() -> PathBuf {
    logs().join("campanas.json")
}
fn state_file() -> PathBuf {
    logs().join("campanas_estado.json")
}

fn fetch(url: &str) -> Result<Value> {
    let r = http::get(url, &[("User-Agent", UA), ("Accept", "application/json")], 30)?;
    if !r.ok() {
        bail!("HTTP {}", r.code);
    }
    r.json()
}

fn fetch_all() -> Result<Vec<Value>> {
    let mut out = vec![];
    let mut cursor = String::new();
    for _ in 0..40 {
        let q = if cursor.is_empty() { String::new() } else { format!("?cursor={}", http::quote(&cursor)) };
        let d = fetch(&format!("{API}/discover{q}"))?;
        let items = arr(&d, "data");
        out.extend_from_slice(items);
        cursor = gs(&d["pagination"], "nextCursor");
        if cursor.is_empty() || items.is_empty() {
            break;
        }
    }
    Ok(out)
}

fn hashtags(text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for t in re!(r"#[A-Za-z0-9_]{2,40}").find_iter(text).map(|m| m.as_str()) {
        if !out.iter().any(|o| o.eq_ignore_ascii_case(t)) {
            out.push(t.into());
        }
    }
    out.truncate(6);
    out
}

fn summary(c: &Value) -> Value {
    let m = &c["metrics"];
    let budget = gf(c, "budgetCents");
    let left = (budget - gf(m, "budgetSpentCents")).max(0.0) / 100.0;
    let cats: Vec<String> = arr(c, "categories").iter().map(|x| gs(x, "id")).collect();
    let mut rates = json!({});
    for p in arr(c, "payouts").iter().filter(|p| gs(p, "payoutType") == "cpm" && gb(p, "platform")) {
        rates[gs(p, "platform")] = json!(gf(p, "rateCents") / 100.0);
    }
    let text = format!("{} {}", gs(c, "name"), gs(c, "description")).to_lowercase();
    let mut kinds: Vec<&str> = INTERES.iter().filter(|(_, w)| w.iter().any(|w| text.contains(w))).map(|x| x.0).collect();
    if cats.iter().any(|x| x == "gaming" || x == "roblox") && !kinds.contains(&"gaming") {
        kinds.push("gaming");
    }
    let plats: Vec<String> = strs(c, "platforms").iter().map(|p| p.to_lowercase()).collect();
    json!({
        "id": c["id"],
        "nombre": gs(c, "name"),
        "marca": gs(c, "organizationName"),
        "descripcion": gs(c, "description"),
        "categorias": cats,
        "plataformas": plats,
        "pago_tipo": gs(c, "payoutType"),
        "cpm_max": gf(c, "cpmMaxRateCents") / 100.0,
        "cpm_min": gf(c, "cpmMinRateCents") / 100.0,
        "cpm_por_plataforma": rates,
        "pago_por_pais": gb(c, "geoPriced"),
        "presupuesto": budget / 100.0,
        "presupuesto_restante": round(left, 2),
        "clippers": gi(m, "creatorCount"),
        "clips_aprobados": gi(m, "approvedSubmissionCount"),
        "vistas": gi(m, "totalViews"),
        "requiere_solicitud": gb(c, "requiresApplication"),
        "privada": gb(c, "private"),
        "estado": gs(c, "status"),
        "lanzada": gsd(c, "launchDate", &gs(c, "createdAt")),
        "hashtags": hashtags(&gs(c, "description")),
        "tipos": kinds,
        "url": format!("https://contentrewards.com/c/campaigns/{}", gs(c, "id")),
    })
}

/// Pago × presupuesto disponible, con extra por tema y por pagar en YouTube.
fn score(s: &Value) -> f64 {
    let left = gf(s, "presupuesto_restante");
    let mut v = gf(s, "cpm_max") * left.max(10.0).log10();
    if gb(s, "tipos") {
        v *= 1.35;
    }
    if strs(s, "plataformas").iter().any(|p| p == "youtube") {
        v *= 1.25;
    }
    // Mucha competencia por poco presupuesto
    let n = gf(s, "clippers");
    if n > 0.0 && left / n < 25.0 {
        v *= 0.7;
    }
    round(v, 3)
}

fn wanted(s: &Value) -> bool {
    let has = |k: &str, list: &[&str]| strs(s, k).iter().any(|x| list.contains(&x.as_str()));
    gs(s, "estado") == "active"
        && !gb(s, "privada")
        && !gb(s, "requiere_solicitud")
        && ["cpm", "pool", ""].contains(&gs(s, "pago_tipo").as_str())
        && !has("categorias", &CATEGORIAS_NO)
        && has("plataformas", &PLATAFORMAS)
        && gf(s, "presupuesto_restante") >= 150.0
        && gf(s, "cpm_max") <= 15.0 // los pagos irreales suelen estar mal configurados
        && !re!(r"(?i)\bugc\b").is_match(&format!("{} {}", gs(s, "nombre"), gs(s, "descripcion"))) // UGC es grabarse uno mismo
        && (gb(s, "tipos") || gf(s, "cpm_max") >= 2.0)
}

pub fn refresh() -> Result<Value> {
    let items = fetch_all()?;
    let mut list: Vec<Value> = items.iter().map(summary).filter(wanted).collect();
    for s in &mut list {
        s["puntaje"] = json!(score(s));
    }
    list.sort_by(|a, b| gf(b, "puntaje").total_cmp(&gf(a, "puntaje")));
    let mut chosen = vec![];
    for mut s in list.into_iter().take(120) {
        let d = fetch(&format!("{API}/{}", http::quote(&gs(&s, "id")))).unwrap_or_default();
        let kinds: Vec<String> =
            arr(&d["data"]["configuration"]["content"], "contentTypes").iter().map(|t| gs(t, "id")).collect();
        if !kinds.is_empty() && !kinds.iter().any(|k| k == "clipping") {
            continue; // solo campañas de cortar videos
        }
        s["tipo_contenido"] = json!(kinds);
        chosen.push(s);
        if chosen.len() >= 60 {
            break;
        }
    }
    let out = json!({"actualizado": now_iso(), "total_publicas": items.len(), "campanas": chosen});
    write_json(&cache(), &out)?;
    Ok(out)
}

pub fn load() -> Value {
    read_json(&cache()).filter(Value::is_object).unwrap_or(json!({"actualizado": "", "total_publicas": 0, "campanas": []}))
}

pub fn load_state() -> Value {
    read_json(&state_file()).filter(Value::is_object).unwrap_or(json!({}))
}

fn find(id: &str) -> Option<Value> {
    if let Some(c) = arr(&load(), "campanas").iter().find(|c| gs(c, "id") == id) {
        return Some(c.clone());
    }
    let mut raw = fetch(&format!("{API}/{}", http::quote(id))).ok()?.get("data").filter(|d| truthy(Some(d)))?.clone();
    let conf = raw["configuration"].clone();
    let plats: Vec<String> = arr(&conf, "payoutModel").iter().map(|p| gs(p, "platform")).filter(|p| !p.is_empty()).collect();
    for (k, v) in [
        ("organizationName", json!(gs(&raw["organization"], "name"))),
        ("platforms", json!(plats)),
        ("budgetCents", json!(gf(&conf, "budget"))),
    ] {
        if raw.get(k).is_none() {
            raw[k] = v;
        }
    }
    Some(summary(&raw))
}

/// Campaña con lo que se guardó en la Mac: instrucciones, logo y texto obligatorio.
pub fn for_clips(id: &str) -> Option<Value> {
    let mut c = find(id)?;
    let st = load_state();
    for k in ["brief", "logo", "caption_extra", "material"] {
        if let Some(v) = st.get(id).and_then(|e| e.get(k)).filter(|v| truthy(Some(v))) {
            c[k] = v.clone();
        }
    }
    Some(c)
}

pub fn set_material(id: &str, url: &str) -> Result<Value> {
    let mut st = load_state();
    if !st[id].is_object() {
        st[id] = json!({});
    }
    publisher::merge(&mut st[id], &json!({"material": url.trim(), "actualizado": now_iso()}));
    write_json(&state_file(), &st)?;
    Ok(st[id].clone())
}

/// Clips de campaña con sus vistas, el tiempo que queda para registrarlos y el ingreso estimado.
pub fn tracker(queue: &[Value]) -> Value {
    let videos = read_json(&logs().join("comunidad_cache.json")).map(|c| arr(&c, "videos").to_vec()).unwrap_or_default();
    let mut by_clip: HashMap<String, i64> = HashMap::new();
    let mut by_video: HashMap<String, i64> = HashMap::new();
    for v in &videos {
        *by_clip.entry(gs(v, "clip_id")).or_default() += gi(v, "views");
        *by_video.entry(gs(v, "id")).or_default() += gi(v, "views");
    }
    let now = Local::now();
    let mut items = vec![];
    for c in queue.iter().filter(|c| gb(c, "campaign")) {
        let camp = &c["campaign"];
        let id = gs(c, "clip_id");
        let log = arr(c, "publish_log");
        let url = ["youtube", "tiktok", "facebook"]
            .iter()
            .find_map(|p| log.iter().rev().find(|l| gs(l, "platform") == *p && gb(l, "ok") && gb(l, "url")))
            .map(|l| gs(l, "url"))
            .unwrap_or_default();
        let mut views = if id.is_empty() { 0 } else { by_clip.get(&id).copied().unwrap_or(0) };
        if views == 0 {
            views = log.iter().map(|l| gs(l, "id")).filter(|i| !i.is_empty()).filter_map(|i| by_video.get(&i)).sum();
        }
        let cpm = [gf(camp, "cpm_max"), gf(camp, "cpm_min")].into_iter().find(|v| *v != 0.0).unwrap_or(0.0);
        let usd = if views > 0 && cpm > 0.0 { round(views as f64 / 1000.0 * cpm, 4) } else { 0.0 };
        let limit = gs(c, "campaign_submit_before");
        let done = gb(c, "campaign_submitted");
        let left = parse_dt(&limit).filter(|_| !done).map(|d| (d - now).num_seconds());
        let (order, urgency) = match left {
            _ if done => (3, "registrado"),
            _ if limit.is_empty() => (2, "sin_publicar"),
            Some(s) if s >= 0 => (0, "urgente"),
            _ => (1, "vencido"),
        };
        let item = json!({
            "clip_id": id, "title": gsd(c, "title", &id), "campaign_id": gs(camp, "id"),
            "campaign_name": gsd(camp, "nombre", "Campaña"), "campaign_url": gs(camp, "url"), "marca": gs(camp, "marca"),
            "status": gs(c, "status"), "published_url": url, "campaign_submitted": done, "campaign_submit_before": limit,
            "remaining_seconds": left, "urgencia": urgency, "views": views, "cpm": round(cpm, 2), "est_usd": round(usd, 2),
        });
        items.push(((order, left.unwrap_or(999_999), -views), usd, item));
    }
    items.sort_by_key(|x| x.0);
    let count = |n: i32| items.iter().filter(|x| x.0.0 == n).count();
    json!({
        "summary": {
            "total_clips": items.len(), "urgentes": count(0), "vencidos": count(1), "registrados": count(3),
            "total_views": items.iter().map(|x| -x.0.2).sum::<i64>(),
            "est_usd_total": round(items.iter().map(|x| x.1).sum(), 2),
        },
        "items": items.iter().map(|x| &x.2).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtra_y_puntua() {
        let c = |extra: Value| {
            let mut c = json!({
                "id": "a", "name": "Podcast de prueba", "status": "active", "payoutType": "cpm", "budgetCents": 100000,
                "cpmMaxRateCents": 200, "platforms": ["YouTube"], "description": "usa #Marca y #marca",
            });
            publisher::merge(&mut c, &extra);
            summary(&c)
        };
        let ok = c(json!({}));
        assert!(wanted(&ok));
        assert_eq!(ok["hashtags"], json!(["#Marca"]));
        assert_eq!(score(&ok), 10.125);
        assert!(!wanted(&c(json!({"description": "UGC en cámara"}))));
        assert!(!wanted(&c(json!({"categories": [{"id": "music"}]}))));
    }
}
