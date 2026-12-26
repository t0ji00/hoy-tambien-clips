//! Comunidad: vistas, comentarios y recomendaciones de los canales conectados.
//! De TikTok solo se cuentan las publicaciones, porque Buffer no entrega vistas.
use crate::clipper::{HOOK_STYLES, hook_style};
use crate::config::*;
use crate::util::*;
use crate::{conexiones, facebook, horario, llm, publisher, re, tiktok, youtube};
use anyhow::{Context, Result, bail};
use chrono::{TimeZone, Utc};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;

const TTL: f64 = 300.0;

fn cache_file() -> PathBuf {
    logs().join("comunidad_cache.json")
}

fn is_question(t: &str) -> bool {
    re!(
        r"(?i)(\?|¿|\b(quien|quién|como|cómo|cual|cuál|donde|dónde|cuando|cuándo|parte\s*2|segunda\s*parte|nombre|stream|canal|link|de\s+donde|de\s+dónde|quienes|quiénes|pasa\s+el|cual\s+es|cuál\s+es)\b)"
    )
    .is_match(t)
}

/// PT1M12S -> 72
fn yt_duration(s: &str) -> f64 {
    let Some(c) = re!(r"^PT(?:(\d+)H)?(?:(\d+)M)?(?:(\d+)S)?$").captures(s) else { return 0.0 };
    let n = |i: usize| c.get(i).and_then(|m| m.as_str().parse::<f64>().ok()).unwrap_or(0.0);
    n(1) * 3600.0 + n(2) * 60.0 + n(3)
}

/// Fecha en UTC, para poder ordenar juntas las de las dos redes.
fn utc(raw: &str) -> String {
    let d = match parse_naive(raw.trim()) {
        Some(n) => Some(Utc.from_utc_datetime(&n)),
        None => parse_dt(raw).map(|d| d.with_timezone(&Utc)),
    };
    d.map_or(raw.trim().to_string(), |d| d.format("%Y-%m-%dT%H:%M:%S+00:00").to_string())
}

fn pct(part: i64, views: i64) -> f64 {
    if views > 0 { round(100.0 * part as f64 / views as f64, 2) } else { 0.0 }
}

/// Clips publicados de verdad, por id de video en cada red.
#[derive(Default)]
struct Local {
    fb: HashMap<String, Value>,
    yt: HashMap<String, Value>,
    yt_recent: Vec<(String, String)>,
    tiktok: usize,
}

fn local_index(queue: &[Value]) -> Local {
    let mut l = Local::default();
    let mut tt = HashSet::new();
    for c in queue {
        for e in arr(c, "publish_log").iter().filter(|e| gb(e, "ok") && gs(e, "mode") == "live") {
            let url = gs(e, "url");
            let pick = |r: &regex::Regex| {
                Some(gs(e, "id")).filter(|i| !i.is_empty()).or_else(|| Some(r.captures(&url)?[1].to_string()))
            };
            match gs(e, "platform").as_str() {
                "youtube" => {
                    if let Some(id) = pick(re!(r"(?:shorts/|youtu\.be/|[?&]v=)([A-Za-z0-9_-]{8,15})")) {
                        l.yt_recent.push((gs(e, "at"), id.clone()));
                        l.yt.insert(id, c.clone());
                    }
                }
                "facebook" => {
                    if let Some(id) = pick(re!(r"(?:reel/|videos/|/posts/|\b)(\d{10,22})")) {
                        l.fb.insert(id, c.clone());
                    }
                }
                "tiktok" => {
                    tt.insert(gs(c, "clip_id"));
                }
                _ => {}
            }
        }
    }
    l.yt_recent.sort_by(|a, b| b.0.cmp(&a.0));
    l.tiktok = tt.len();
    l
}

struct Row<'a> {
    platform: &'a str,
    id: &'a str,
    title: String,
    duration: f64,
    views: i64,
    likes: i64,
    comments: i64,
    published: String,
    url: String,
    thumb: String,
}

fn row(r: Row, clip: Option<&Value>) -> Value {
    let null = Value::Null;
    let c = clip.unwrap_or(&null);
    let title = gsd(c, "title", &r.title);
    let own = gf(c, "duration");
    let part2 = clip.is_some_and(|c| gs(c, "source_url").starts_with("http") || publisher::source_path(c).is_some());
    json!({
        "platform": r.platform, "id": r.id, "clip_id": gs(c, "clip_id"), "stream_id": gs(c, "stream_id"),
        "hook_style": gsd(c, "hook_style", hook_style(&title)), "title": title, "can_part2": part2,
        "streamer_name": gs(c, "streamer_name").trim(), "duration": round(if own > 0.0 { own } else { r.duration }, 1),
        "score": c["score"], "views": r.views, "likes": r.likes, "comments": r.comments,
        "engagement_pct": pct(r.likes + r.comments, r.views), "published_at": utc(&r.published),
        "url": r.url, "thumbnail": r.thumb,
    })
}

type Fetched = (Value, Vec<Value>, Vec<Value>);

// --- YouTube -------------------------------------------------------------------------

fn fetch_youtube(l: &Local) -> Fetched {
    let st = youtube::status();
    let mut info = json!({
        "connected": st["connected"], "name": gsd(&st, "channel_name", "YouTube"), "channel_id": st["channel_id"],
        "subscribers": 0, "channel_views": 0, "total_videos": 0, "videos_count": 0, "comments_count": 0, "error": "",
    });
    if !gb(&info, "connected") {
        return (info, vec![], vec![]);
    }
    match read_youtube(l, &mut info) {
        Ok((v, c)) => {
            info["videos_count"] = json!(v.len());
            info["comments_count"] = json!(c.len());
            (info, v, c)
        }
        Err(e) => {
            info["error"] = json!(format!("YouTube no respondió: {}", cut(&e.to_string(), 220)));
            (info, vec![], vec![])
        }
    }
}

fn read_youtube(l: &Local, info: &mut Value) -> Result<(Vec<Value>, Vec<Value>)> {
    let r = youtube::api("channels", &[("part", "snippet,statistics,contentDetails"), ("mine", "true")])?;
    let ch = arr(&r, "items").first().context("La cuenta conectada no tiene un canal de YouTube activo.")?;
    let channel = gs(ch, "id");
    let name = gsd(&ch["snippet"], "title", &gs(info, "name"));
    let s = &ch["statistics"];
    publisher::merge(
        info,
        &json!({
            "channel_id": channel, "name": name, "subscribers": gi(s, "subscriberCount"),
            "channel_views": gi(s, "viewCount"), "total_videos": gi(s, "videoCount"),
        }),
    );

    // Hasta 100 videos: primero los de la cola, luego los del canal
    let mut ids: Vec<String> = vec![];
    let mut add = |id: String| {
        if !id.is_empty() && ids.len() < 100 && !ids.contains(&id) {
            ids.push(id);
        }
    };
    l.yt_recent.iter().for_each(|x| add(x.1.clone()));
    let uploads = gs(&ch["contentDetails"]["relatedPlaylists"], "uploads");
    if !uploads.is_empty() {
        let p = [("part", "contentDetails"), ("playlistId", uploads.as_str()), ("maxResults", "25")];
        if let Ok(r) = youtube::api("playlistItems", &p) {
            arr(&r, "items").iter().for_each(|i| add(gs(&i["contentDetails"], "videoId")));
        }
    }

    let mut videos = vec![];
    for chunk in ids.chunks(50) {
        let r = youtube::api("videos", &[("part", "snippet,statistics,contentDetails"), ("id", &chunk.join(","))])?;
        for it in arr(&r, "items") {
            let id = gs(it, "id");
            let (sn, st) = (&it["snippet"], &it["statistics"]);
            let thumb = ["medium", "default", "high"].iter().map(|k| gs(&sn["thumbnails"][k], "url")).find(|u| !u.is_empty());
            videos.push(row(
                Row {
                    platform: "youtube",
                    id: &id,
                    title: gsd(sn, "title", &id),
                    duration: yt_duration(&gs(&it["contentDetails"], "duration")),
                    views: gi(st, "viewCount"),
                    likes: gi(st, "likeCount"),
                    comments: gi(st, "commentCount"),
                    published: gs(sn, "publishedAt"),
                    url: format!("https://youtube.com/shorts/{id}"),
                    thumb: thumb.unwrap_or_default(),
                },
                l.yt.get(&id),
            ));
        }
    }

    let ask = |key: &str, val: &str, max: &str| {
        let p = [("part", "snippet"), (key, val), ("maxResults", max), ("order", "time"), ("textFormat", "plainText")];
        youtube::api("commentThreads", &p).map(|r| arr(&r, "items").to_vec())
    };
    let threads = ask("allThreadsRelatedToChannelId", &channel, "40").unwrap_or_else(|_| {
        let mut v: Vec<&Value> = videos.iter().filter(|v| gi(v, "comments") > 0).collect();
        v.sort_by_key(|v| std::cmp::Reverse(gs(v, "published_at")));
        v.iter().take(8).filter_map(|v| ask("videoId", &gs(v, "id"), "10").ok()).flatten().collect()
    });
    let mut seen = HashSet::new();
    let mut comments = vec![];
    for t in &threads {
        let ts = &t["snippet"];
        let top = &ts["topLevelComment"]["snippet"];
        let id = gsd(&ts["topLevelComment"], "id", &gs(t, "id"));
        let text = gsd(top, "textDisplay", &gs(top, "textOriginal")).trim().to_string();
        if id.is_empty() || text.is_empty() || !seen.insert(id.clone()) {
            continue;
        }
        let vid = gsd(ts, "videoId", &gs(top, "videoId"));
        let null = Value::Null;
        let v = videos.iter().find(|v| gs(v, "id") == vid).unwrap_or(&null);
        comments.push(json!({
            "id": id, "platform": "youtube", "author": gsd(top, "authorDisplayName", "Usuario de YouTube"),
            "likes": gi(top, "likeCount"), "reply_count": gi(ts, "totalReplyCount"), "created_at": utc(&gs(top, "publishedAt")),
            "url": if vid.is_empty() { String::new() } else { format!("https://www.youtube.com/watch?v={vid}&lc={id}") },
            "video_id": vid, "video_title": gsd(v, "title", "Short de YouTube"), "streamer_name": gs(v, "streamer_name"),
            "is_question": is_question(&text), "text": text,
        }));
    }
    Ok((videos, comments))
}

// --- Facebook ------------------------------------------------------------------------

fn insight_views(id: &str, token: &str) -> i64 {
    ["fb_reels_total_plays", "total_video_views"]
        .iter()
        .find_map(|m| {
            let r = facebook::get(&format!("{id}/video_insights"), token, &[("metric", m)]).ok()?;
            arr(&r, "data").iter().find_map(|i| arr(i, "values").first()?.get("value").and_then(num))
        })
        .unwrap_or(0.0) as i64
}

/// Meta rechaza a veces algún campo: se prueba con menos hasta que responda. Devuelve si trajo las vistas.
fn fb_videos(page: &str, token: &str) -> Result<(Vec<Value>, bool)> {
    let base = "description,created_time,permalink_url,length";
    let likes = "likes.summary(true).limit(0)";
    let com = "comments.summary(true).limit(6){id,from,message,created_time,like_count}";
    let com2 = "comments.summary(true).limit(6){id,message,created_time,like_count}";
    let mut last = None;
    for (edge, title) in [("videos", "id,title,"), ("video_reels", "id,")] {
        let mut variants = vec![
            format!("{title}{base},{likes},{com}"),
            format!("{title}{base},{likes},{com2}"),
            format!("{title}{base}"),
        ];
        if edge == "videos" {
            variants.insert(0, format!("{title}{base},views,{likes},{com}"));
        }
        for f in variants {
            match facebook::get(&format!("{page}/{edge}"), token, &[("fields", &f), ("limit", "30")]) {
                Ok(r) if gb(&r, "data") => return Ok((arr(&r, "data").to_vec(), f.contains(",views,"))),
                Ok(_) if edge == "video_reels" => return Ok((vec![], false)),
                Ok(_) => break,
                Err(e) => last = Some(e),
            }
        }
    }
    last.map_or(Ok((vec![], false)), Err)
}

fn fetch_facebook(l: &Local) -> Fetched {
    let mut info = json!({
        "connected": false, "name": "Facebook", "followers": 0, "fans": 0, "videos_count": 0, "comments_count": 0, "error": "",
    });
    let Some((page, token)) = facebook::credentials() else { return (info, vec![], vec![]) };
    info["connected"] = json!(true);
    let fail = |mut info: Value, msg: &str, e: anyhow::Error| {
        info["error"] = json!(format!("{msg}: {}", cut(&e.to_string(), 220)));
        (info, vec![], vec![])
    };
    match facebook::get(&page, &token, &[("fields", "name,followers_count,fan_count")]) {
        Ok(p) => {
            info["name"] = json!(gsd(&p, "name", "Hoy También"));
            info["followers"] = json!(if gb(&p, "followers_count") { gi(&p, "followers_count") } else { gi(&p, "fan_count") });
            info["fans"] = json!(gi(&p, "fan_count"));
        }
        Err(e) => return fail(info, "Facebook no respondió", e),
    }
    let (raw, has_views) = match fb_videos(&page, &token) {
        Ok(r) => r,
        Err(e) => return fail(info, "No se pudieron leer los Reels de Facebook", e),
    };
    let (mut videos, mut comments, mut seen, mut asked) = (vec![], vec![], HashSet::new(), 0);
    for it in &raw {
        let id = gs(it, "id");
        if id.is_empty() {
            continue;
        }
        let link = match gs(it, "permalink_url").trim() {
            "" => format!("https://www.facebook.com/reel/{id}"),
            p if p.starts_with('/') => format!("https://www.facebook.com{p}"),
            p => p.to_string(),
        };
        let mut views = if has_views { gi(it, "views") } else { 0 };
        if views == 0 && asked < 12 {
            views = insight_views(&id, &token);
            asked += 1;
        }
        let items = arr(&it["comments"], "data");
        let total = gi(&it["comments"]["summary"], "total_count");
        let desc = gsd(it, "title", &gs(it, "description"));
        let first = desc.trim().lines().next().map(|x| cut(x.trim(), 120)).unwrap_or(format!("Reel {id}"));
        let v = row(
            Row {
                platform: "facebook",
                id: &id,
                title: first,
                duration: gf(it, "length"),
                views,
                likes: gi(&it["likes"]["summary"], "total_count"),
                comments: if total == 0 { items.len() as i64 } else { total },
                published: gs(it, "created_time"),
                url: link.clone(),
                thumb: String::new(),
            },
            l.fb.get(&id),
        );
        for c in items {
            let (cid, text) = (gs(c, "id"), gs(c, "message").trim().to_string());
            if cid.is_empty() || text.is_empty() || !seen.insert(cid.clone()) {
                continue;
            }
            comments.push(json!({
                "id": cid, "platform": "facebook", "author": gsd(&c["from"], "name", "Usuario de Facebook"),
                "likes": gi(c, "like_count"), "reply_count": 0, "created_at": utc(&gs(c, "created_time")), "video_id": id,
                "video_title": v["title"], "streamer_name": v["streamer_name"], "url": link,
                "is_question": is_question(&text), "text": text,
            }));
        }
        videos.push(v);
    }
    info["videos_count"] = json!(videos.len());
    info["comments_count"] = json!(comments.len());
    (info, videos, comments)
}

// --- Resúmenes -----------------------------------------------------------------------

#[derive(Default)]
struct Group {
    name: String,
    clips: i64,
    views: i64,
    likes: i64,
    comments: i64,
    best: i64,
    platforms: BTreeSet<String>,
}

impl Group {
    fn avg(&self) -> f64 {
        round(self.views as f64 / self.clips.max(1) as f64, 1)
    }
}

fn group(videos: &[Value], key: impl Fn(&Value) -> String) -> Vec<Group> {
    let mut out: Vec<Group> = vec![];
    for v in videos {
        let k = key(v);
        let i = out.iter().position(|g| g.name == k).unwrap_or_else(|| {
            out.push(Group { name: k, ..Default::default() });
            out.len() - 1
        });
        let g = &mut out[i];
        g.clips += 1;
        g.views += gi(v, "views");
        g.likes += gi(v, "likes");
        g.comments += gi(v, "comments");
        g.best = g.best.max(gi(v, "views"));
        g.platforms.insert(gs(v, "platform"));
    }
    out
}

fn by_streamer(videos: &[Value]) -> Vec<Value> {
    let mut g = group(videos, |v| gsd(v, "streamer_name", "Sin streamer"));
    g.sort_by_key(|x| -x.views);
    g.iter()
        .map(|x| {
            json!({
                "streamer_name": x.name, "clips": x.clips, "views": x.views, "avg_views": x.avg(), "likes": x.likes,
                "comments": x.comments, "best_views": x.best, "platforms": x.platforms,
            })
        })
        .collect()
}

/// Rendimiento por estilo de gancho, para las pruebas A/B.
fn by_hook(videos: &[Value]) -> Vec<Value> {
    let mut g = group(videos, |v| gsd(v, "hook_style", hook_style(&gs(v, "title"))));
    g.sort_by(|a, b| b.avg().total_cmp(&a.avg()).then(b.views.cmp(&a.views)).then(b.clips.cmp(&a.clips)));
    let win = g.iter().position(|x| x.clips >= 2 && x.views > 0);
    g.iter()
        .enumerate()
        .map(|(i, x)| {
            let label = HOOK_STYLES.iter().find(|h| h.0 == x.name).map_or(x.name.as_str(), |h| h.1);
            json!({
                "style": x.name, "label": label, "clips": x.clips, "views": x.views, "avg_views": x.avg(), "likes": x.likes,
                "engagement_pct": pct(x.likes + x.comments, x.views), "winner": Some(i) == win,
            })
        })
        .collect()
}

fn fmt_avg(v: f64) -> String {
    if v < 10.0 { format!("{v:.1}") } else { miles(round(v, 0) as i64) }
}

fn recommendations(q: &[Value], videos: &[Value], streamers: &[Value], comments: &[Value], plats: &Value, hooks: &[Value]) -> Vec<Value> {
    let mut out = vec![];
    let mut rec = |lvl: &str, title: String, txt: String| out.push(json!({"lvl": lvl, "title": title, "txt": txt}));

    let camps =
        q.iter().filter(|c| gb(c, "campaign") && gb(c, "campaign_submit_before") && !gb(c, "campaign_submitted")).count();
    if camps > 0 {
        rec("alta", format!("{camps} clip(s) de campaña por registrar"), "Tienes clips publicados asociados a campañas pagadas que todavía no se marcan como registrados. En Content Rewards suelen exigir registro en menos de 30 minutos.".into());
    }
    if let Some(b) = publisher::youtube_blocked() {
        let when = b.format("%I:%M %p del %d/%m");
        rec("media", "Límite temporal de subidas en YouTube".into(), format!("YouTube pausó temporalmente las subidas nuevas. Se reintentará después de las {when}."));
    }
    for cx in conexiones::summary() {
        if gb(&cx, "conectado") && gb(&cx, "aviso") && gs(&cx, "id") != "youtube" {
            rec("media", format!("Revisa la conexión de {}", gs(&cx, "nombre")), cut(&gs(&cx, "aviso"), 220));
        }
    }
    for (k, label) in [("facebook", "Facebook"), ("youtube", "YouTube")] {
        let e = gs(&plats[k], "error");
        if !e.is_empty() {
            rec("media", format!("Aviso al leer métricas de {label}"), cut(&e, 220));
        }
    }
    let review = q.iter().filter(|c| gs(c, "status") == "pendiente_revision").count();
    if review > 0 {
        rec("media", format!("{review} clip(s) esperando revisión"), "Ve a la pestaña Clips para aprobar, aplicar zoom/énfasis o descartar antes de que se acumulen.".into());
    }

    let total: i64 = videos.iter().map(|v| gi(v, "views")).sum();
    let avg = total as f64 / videos.len().max(1) as f64;
    let mut part2 = None;
    if videos.len() >= 4 && avg > 0.0 {
        let named = |min: i64| streamers.iter().filter(move |s| gs(s, "streamer_name") != "Sin streamer" && gi(s, "clips") >= min);
        let a = |s: &Value| gf(s, "avg_views");
        if let Some(t) = named(2).filter(|s| a(s) >= avg * 1.4).max_by(|x, y| a(x).total_cmp(&a(y))) {
            rec(
                "ok",
                format!("{} está rindiendo {:.1}× arriba del promedio", gs(t, "streamer_name"), a(t) / avg),
                format!("Promedia {} vistas en {} clip(s) (media del canal: {}). Conviene priorizarlo en Streamers y Piloto automático.", fmt_avg(a(t)), gi(t, "clips"), fmt_avg(avg)),
            );
        }
        let views = |v: &Value| gf(v, "views");
        let hit = videos
            .iter()
            .find(|v| views(v) >= (avg * 2.0).max(150.0))
            .or_else(|| videos.iter().find(|v| gb(v, "can_part2") && views(v) >= (avg * 3.0).max(10.0)));
        if let Some(v) = hit {
            let of = Some(gs(v, "streamer_name")).filter(|s| !s.is_empty()).map(|s| format!(" de {s}")).unwrap_or_default();
            rec(
                "ok",
                "Oportunidad de Parte 2".into(),
                format!("«{}»{of} lleva {} vistas ({:.1}× el promedio). Saca otros momentos de ese mismo directo.", cut(&gs(v, "title"), 70), miles(gi(v, "views")), views(v) / avg),
            );
            if gb(v, "can_part2") && gb(v, "clip_id") {
                part2 = Some(gs(v, "clip_id"));
            }
        }
        let ab: Vec<&Value> = hooks.iter().filter(|h| gi(h, "clips") >= 2 && a(h) > 0.0).collect();
        if ab.len() >= 2 && a(ab[0]) >= a(ab[1]) * 1.3 {
            rec(
                "ok",
                format!("Gancho ganador A/B: {}", gs(ab[0], "label")),
                format!("Promedia {} vistas ({} clips) frente a {} de «{}». La IA ya lo priorizará en próximos cortes.", fmt_avg(a(ab[0])), gi(ab[0], "clips"), fmt_avg(a(ab[1])), gs(ab[1], "label")),
            );
        }
        if let Some(l) = named(3).filter(|s| a(s) < avg * 0.4).min_by(|x, y| a(x).total_cmp(&a(y))) {
            rec(
                "baja",
                format!("Bajo alcance en clips de {}", gs(l, "streamer_name")),
                format!("Promedia {} vistas en {} clip(s). Prueba cambiar el gancho de los primeros 2 segundos o pausarlo temporalmente.", fmt_avg(a(l)), gi(l, "clips")),
            );
        }
    }

    let mut buckets: [(&str, Vec<f64>); 3] = [("<35 s", vec![]), ("35–55 s", vec![]), (">55 s", vec![])];
    for v in videos {
        let d = gf(v, "duration");
        if d > 0.0 {
            buckets[if d < 35.0 { 0 } else if d <= 55.0 { 1 } else { 2 }].1.push(gf(v, "views"));
        }
    }
    let used: Vec<_> = buckets.iter().filter(|b| !b.1.is_empty()).collect();
    if used.len() >= 2 && used.iter().map(|b| b.1.len()).sum::<usize>() >= 6 {
        let m = |b: &(&str, Vec<f64>)| b.1.iter().sum::<f64>() / b.1.len() as f64;
        if let Some(b) = used.iter().rev().max_by(|x, y| m(x).total_cmp(&m(y))).filter(|b| m(b) > 0.0) {
            rec("ok", format!("Tu duración más fuerte es {}", b.0), format!("En esa franja promedias {} vistas por clip ({} medidos). Mantén la mayoría de los cortes ahí.", fmt_avg(m(b)), b.1.len()));
        }
    }
    let asks = comments.iter().filter(|c| gb(c, "is_question")).count();
    if asks > 0 {
        rec("media", format!("{asks} pregunta(s) de la audiencia sin filtrar"), "Responder preguntas en los comentarios impulsa el alcance orgánico en Reels y Shorts. Filtra por «Solo preguntas» abajo para abrirlas directo.".into());
    } else if videos.len() >= 5 && total > 0 && comments.is_empty() {
        rec("baja", "Aún no hay comentarios en tus clips recientes".into(), "Termina el caption con una pregunta corta o polémica sana (ej. «¿Quién tuvo la razón aquí?») para activar el debate.".into());
    }
    if out.is_empty() {
        out.push(json!({"lvl": "ok", "title": "Todo se ve en orden", "txt": "Tus canales conectados respondieron bien y no hay alertas urgentes ahora mismo. Sigue midiendo tras tus próximas publicaciones."}));
    }
    if let (Some(id), Some(r)) = (part2, out.iter_mut().find(|r| gs(r, "title") == "Oportunidad de Parte 2")) {
        r["action"] = json!({"type": "parte2", "clip_id": id, "label": "⚡ Parte 2"});
    }
    out
}

/// Métricas, comentarios y recomendaciones; se guardan 5 minutos.
pub fn data(force: bool) -> Value {
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !force {
        if let Some(mut c) = read_json(&cache_file()).filter(|c| epoch() - gf(c, "_cached_at_ts") <= TTL) {
            c["cached"] = json!(true);
            if let Some(o) = c.as_object_mut() {
                o.shift_remove("_cached_at_ts");
            }
            return c;
        }
    }
    let queue = load_queue();
    let l = local_index(&queue);
    let ((yt, yt_v, yt_c), (fb, fb_v, fb_c)) = std::thread::scope(|s| {
        let y = s.spawn(|| fetch_youtube(&l));
        let f = fetch_facebook(&l);
        (y.join().unwrap_or((json!({"connected": false, "error": "YouTube no respondió"}), vec![], vec![])), f)
    });
    let sum = |v: &[Value], k: &str| v.iter().map(|x| gi(x, k)).sum::<i64>();
    let (fb_views, yt_views) = (sum(&fb_v, "views"), sum(&yt_v, "views"));
    let plats = json!({
        "facebook": fb, "youtube": yt,
        "tiktok": {
            "connected": tiktok::connected(), "name": Some(tiktok::account_name()).filter(|n| !n.is_empty()).unwrap_or("TikTok".into()),
            "published_count": l.tiktok, "note": "Buffer no expone vistas ni comentarios de TikTok desde esta conexión.",
        },
    });
    let mut videos = fb_v;
    videos.extend(yt_v);
    videos.sort_by_key(|v| std::cmp::Reverse((gi(v, "views"), gi(v, "likes"), gs(v, "published_at"))));
    let mut comments = fb_c;
    comments.extend(yt_c);
    comments.sort_by_key(|c| std::cmp::Reverse(gs(c, "created_at")));
    comments.truncate(60);
    let (streamers, hooks) = (by_streamer(&videos), by_hook(&videos));
    let mut out = json!({
        "updated_at": now_iso(),
        "cached": false,
        "summary": {
            "fb_followers": gi(&fb, "followers"), "yt_subscribers": gi(&yt, "subscribers"),
            "yt_channel_views": gi(&yt, "channel_views"), "total_views": fb_views + yt_views, "fb_views": fb_views,
            "yt_views": yt_views, "total_likes": sum(&videos, "likes"), "total_comments": sum(&videos, "comments"),
            "comments_loaded": comments.len(), "clips_measured": videos.len(), "tiktok_published": l.tiktok,
        },
        "recommendations": recommendations(&queue, &videos, &streamers, &comments, &plats, &hooks),
        "platforms": plats,
        "peak_hours": horario::analyze(Some(&videos)),
        "part2_candidate": videos.iter().find(|v| gb(v, "can_part2") && gi(v, "views") > 0),
        "videos": videos, "streamers": streamers, "hook_ab": hooks, "comments": comments,
    });
    let mut saved = out.clone();
    saved["_cached_at_ts"] = json!(epoch());
    let _ = write_json(&cache_file(), &saved);
    out["cached"] = json!(false);
    out
}

/// Dos respuestas cortas para un comentario, con IA o de respaldo.
pub fn suggest(text: &str, title: &str, streamer: &str, platform: &str) -> Result<Value> {
    let text = text.trim();
    if text.is_empty() {
        bail!("El comentario está vacío.");
    }
    let s = llm::for_replies(&Settings::load());
    let fallback = json!({"source": "local", "replies": [
        {"tono": "Cercano", "texto": "¡Gracias por comentar! 🙌 ¿Te gustaría ver Parte 2 de ese momento?"},
        {"tono": "Debate", "texto": "Buen punto. ¿Y tú qué habrías hecho ahí en vivo? Te leo 👇"},
    ]});
    if !llm::ready(&s) {
        return Ok(fallback);
    }
    let schema = json!({
        "type": "object",
        "properties": {"replies": {"type": "array", "items": {
            "type": "object",
            "properties": {"tono": {"type": "string"}, "texto": {"type": "string"}},
            "required": ["tono", "texto"],
        }}},
        "required": ["replies"],
    });
    let system = "Eres community manager del canal de clips 'Hoy También'. \
        Genera exactamente 2 respuestas cortas (máximo 18 palabras cada una), naturales, en español caribeño neutro, \
        cercanas y que fomenten que la gente siga comentando. Sin insultos ni spam. \
        La primera con tono 'Cercano' y la segunda con tono 'Debate'.";
    let or = |v: &str| if v.is_empty() { "N/A".to_string() } else { v.to_string() };
    let prompt = format!(
        "Red: {platform}\nStreamer: {}\nClip: {}\nComentario del espectador: {}\n\n\
         Devuelve JSON con 'replies' (lista de 2 objetos con 'tono' y 'texto').",
        or(streamer), or(title), cut(text, 400)
    );
    let out = llm::ask(&s, "respuestas", system, &prompt, &schema, 45).map(|x| x.0).unwrap_or_default();
    let items: Vec<Value> = arr(&out, "replies")
        .iter()
        .filter(|x| !gs(x, "texto").trim().is_empty())
        .take(2)
        .map(|x| json!({"tono": cut(&gsd(x, "tono", "Sugerencia"), 20), "texto": cut(gs(x, "texto").trim(), 260)}))
        .collect();
    Ok(if items.is_empty() { fallback } else { json!({"source": s.llm_backend, "replies": items}) })
}

pub fn reply_facebook(id: &str, msg: &str) -> Result<Value> {
    let (id, msg) = (id.trim(), msg.trim());
    if msg.is_empty() || !re!(r"^\d+(_\d+)*$").is_match(id) {
        bail!("Falta el comentario o el texto de la respuesta.");
    }
    let (_, token) = facebook::credentials().context("Facebook no está conectado en Hoy También.")?;
    let r = facebook::post(&format!("{id}/comments"), &token, &[("message", msg)])?;
    Ok(json!({"id": gs(&r, "id"), "ok": true}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fechas_y_duraciones() {
        assert_eq!(yt_duration("PT1H1M12S"), 3672.0);
        assert_eq!(yt_duration("PT45S"), 45.0);
        assert_eq!(utc("2026-12-25T10:00:00+0000"), "2026-12-25T10:00:00+00:00");
        assert_eq!(utc("2026-12-25T10:00:00Z"), "2026-12-25T10:00:00+00:00");
    }

    #[test]
    fn preguntas() {
        assert!(is_question("De donde es ese stream") && is_question("parte 2"));
        assert!(!is_question("jajaja buenísimo"));
    }

    #[test]
    fn gancho_ganador() {
        let v = |s: &str, n: i64| json!({"hook_style": s, "views": n, "platform": "youtube"});
        let h = by_hook(&[v("intriga", 900), v("pregunta", 100), v("pregunta", 200)]);
        assert_eq!((gs(&h[0], "style"), gb(&h[0], "winner"), gb(&h[1], "winner")), ("intriga".into(), false, true));
    }
}
