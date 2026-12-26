//! Agente 1: busca directos y videos recientes de los canales configurados.
use crate::config::*;
use crate::util::*;
use crate::{re, sv};
use chrono::{Duration, Local, TimeZone};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Clone, Debug, Default)]
pub struct Candidate {
    pub id: String,
    pub title: String,
    pub url: String,
    pub streamer_id: String,
    pub streamer_name: String,
    pub handle: String,
    pub platform: String,
    pub duration: f64,
    pub view_count: i64,
    pub upload_date: String,
    pub tags: Vec<String>,
    pub is_demo: bool,
    /// "directo", "video" o "vivo"
    pub kind: String,
}

impl Candidate {
    pub fn to_value(&self) -> Value {
        json!({
            "id": self.id, "title": self.title, "url": self.url, "streamer_id": self.streamer_id,
            "streamer_name": self.streamer_name, "handle": self.handle, "platform": self.platform,
            "duration": self.duration, "view_count": self.view_count, "upload_date": self.upload_date,
            "tags": self.tags, "is_demo": self.is_demo, "kind": self.kind,
        })
    }
}

fn entries(target: &str, limit: usize) -> Vec<Value> {
    let Some(yt) = find_bin("yt-dlp") else { return vec![] };
    let a = sv!["--flat-playlist", "--dump-json", "--no-warnings", "--playlist-end", limit, target];
    match run(&mut args(&yt, &a), None, 60) {
        Ok(o) if o.ok => o.text().lines().filter_map(|l| serde_json::from_str(l.trim()).ok()).collect(),
        _ => vec![],
    }
}

/// Qué buscar (directos / videos) y antigüedad máxima de los videos.
pub fn content_sources() -> (BTreeSet<String>, i64) {
    let raw = env_or("CONTENT_SOURCES", "directos,videos").to_lowercase();
    let mut k: BTreeSet<String> =
        raw.split(',').map(|x| x.trim().to_string()).filter(|x| x == "directos" || x == "videos").collect();
    if k.is_empty() {
        k = ["directos".to_string(), "videos".to_string()].into();
    }
    (k, env_int("VIDEO_MAX_AGE_DAYS", 60).clamp(7, 365))
}

fn channel_base(url: &str) -> String {
    re!(r"/(streams|videos|shorts|featured|live)/?$").replace(url.trim().trim_end_matches('/'), "").into_owned()
}

fn upload_date(url: &str) -> String {
    let Some(yt) = find_bin("yt-dlp") else { return String::new() };
    let a = sv!["--skip-download", "--no-warnings", "--no-playlist", "--print", "%(upload_date)s", url];
    let out = run(&mut args(&yt, &a), None, 60).map(|o| o.text()).unwrap_or_default();
    let v = out.trim().lines().last().unwrap_or("").trim().to_string();
    if re!(r"^\d{8}$").is_match(&v) { v } else { String::new() }
}

fn handle_of(s: &Value) -> String {
    gsd(s, "handle", &format!("@{}", gs(s, "id")))
}

fn to_candidate(e: &Value, s: &Value) -> Option<Candidate> {
    let vid = gs(e, "id").trim().to_string();
    let mut url = gsd(e, "url", &gs(e, "webpage_url")).trim().to_string();
    if vid.is_empty() {
        return None;
    }
    if !url.starts_with("http") {
        url = format!("https://www.youtube.com/watch?v={vid}");
    }
    // Fuera los directos que aún no empiezan, siguen al aire o no tienen grabación lista
    if matches!(gs(e, "live_status").to_lowercase().as_str(), "is_upcoming" | "is_live" | "post_live") {
        return None;
    }
    let duration = gf(e, "duration");
    if duration < 180.0 {
        return None;
    }
    let mut date = gs(e, "upload_date");
    if date.is_empty() && gb(e, "timestamp") {
        date = Local.timestamp_opt(gi(e, "timestamp"), 0).single().map(|d| d.format("%Y%m%d").to_string()).unwrap_or_default();
    }
    let mut tags = strs(s, "tags");
    if s.get("tags").is_none() {
        tags = vec![gs(s, "id"), "clips".into()];
    }
    Some(Candidate {
        id: vid,
        title: gsd(e, "title", &format!("Directo de {}", gs(s, "name"))).trim().into(),
        url,
        streamer_id: gs(s, "id"),
        streamer_name: gs(s, "name"),
        handle: handle_of(s),
        platform: gsd(e, "ie_key", "youtube").to_lowercase(),
        duration,
        view_count: gi(e, "view_count"),
        upload_date: date,
        tags,
        is_demo: false,
        kind: "directo".into(),
    })
}

fn fails_file() -> std::path::PathBuf {
    logs().join("fuentes_fallidas.json")
}

/// Contenidos que fallaron 3 veces: no se vuelven a intentar.
fn failed_ids() -> Vec<String> {
    let d = read_json(&fails_file()).unwrap_or(json!({}));
    d.as_object().map(|m| m.iter().filter(|(_, n)| num(n).unwrap_or(0.0) >= 3.0).map(|(k, _)| k.clone()).collect()).unwrap_or_default()
}

pub fn note_failure(id: &str) {
    let mut d = read_json(&fails_file()).filter(Value::is_object).unwrap_or(json!({}));
    d[id] = json!(gi(&d, id) + 1);
    let _ = write_json(&fails_file(), &d);
}

fn priority(s: &Value) -> i64 {
    s.get("priority").and_then(num).unwrap_or(99.0) as i64
}

pub fn find_streams(log: &Logger, max: usize, filter: Option<&str>, demo: bool) -> Vec<Candidate> {
    let mut streamers = load_streamers();
    match filter {
        Some(f) => streamers.retain(|s| gs(s, "id").to_lowercase() == f.to_lowercase()),
        None => streamers.retain(|s| gb(s, "enabled")),
    }
    streamers.sort_by_key(priority);
    let today = Local::now().format("%Y%m%d").to_string();

    if demo {
        log.log("radar", "Modo demo activo: generando directo de prueba.");
        let s = streamers.first().cloned().unwrap_or_else(|| {
            json!({"id": "ejemplo", "name": "Canal de ejemplo", "handle": "@canal_de_ejemplo", "tags": ["viral", "clips"]})
        });
        return vec![Candidate {
            id: format!("demo-{}-{}", gs(&s, "id"), Local::now().format("%Y%m%d%H%M")),
            title: format!("Directo de prueba — {} (Hoy También Clips)", gs(&s, "name")),
            url: "demo://local".into(),
            streamer_id: gs(&s, "id"),
            streamer_name: gs(&s, "name"),
            handle: handle_of(&s),
            platform: "demo".into(),
            duration: 90.0,
            view_count: 125000,
            upload_date: today,
            tags: strs(&s, "tags"),
            is_demo: true,
            kind: "directo".into(),
        }];
    }
    if find_bin("yt-dlp").is_none() {
        log.log("radar", "yt-dlp no está instalado. Ejecuta 'Instalar dependencias.command' o usa modo demo.");
        return vec![];
    }

    let processed = load_processed();
    let mut done: HashSet<String> = processed.keys().cloned().collect();
    for v in processed.values() {
        if let Some((_, rest)) = gs(v, "url").split_once("/downloads/") {
            let folder = rest.split('/').next().unwrap_or("");
            if !folder.is_empty() {
                done.insert(folder.into());
                done.insert(folder.rsplit('_').next().unwrap_or("").into());
            }
        }
    }
    done.extend(failed_ids());

    if env("HT_PILOTO") == "1" && filter.is_none() {
        // Rota: primero el creador que lleva más tiempo sin clips
        let mut last: HashMap<String, String> = HashMap::new();
        for v in processed.values() {
            let e = last.entry(gs(v, "streamer")).or_default();
            *e = gs(v, "processed_at").max(e.clone());
        }
        let latest = last.iter().max_by_key(|(_, t)| (*t).clone()).map(|(n, _)| n.clone()).unwrap_or_default();
        // "frecuente": se alterna con los demás en vez de esperar toda la vuelta
        streamers.sort_by_key(|s| {
            let n = gs(s, "name");
            (!(gb(s, "frecuente") && n != latest), last.get(&n).cloned().unwrap_or_default(), priority(s))
        });
    }

    let mut found: Vec<Candidate> = vec![];
    let total = streamers.len().max(1);
    let (kinds, max_age) = content_sources();
    let (directos, videos) = (kinds.contains("directos"), kinds.contains("videos"));
    let cutoff = (Local::now() - Duration::days(max_age)).format("%Y%m%d").to_string();
    for (i, s) in streamers.iter().enumerate() {
        if found.len() >= max {
            break;
        }
        let name = gs(s, "name");
        write_progress(Prog {
            active: true,
            stage: "radar",
            percent: Some(i as f64 / total as f64 * 100.0),
            detail: &format!("Buscando directos y videos de {name} ({}/{total})...", i + 1),
            streamer: &name,
            ..Default::default()
        });
        let que = kinds.iter().cloned().collect::<Vec<_>>().join(" y ");
        log.log("radar", format!("Buscando {que} recientes de {name}..."));

        let base = if gb(s, "channel_url") { channel_base(&gs(s, "channel_url")) } else { String::new() };
        let mut targets: Vec<(&str, String)> = vec![];
        if !base.is_empty() {
            if directos {
                targets.push(("directo", format!("{base}/streams")));
            }
            if videos && s.get("include_videos").is_none_or(|v| truthy(Some(v))) {
                targets.push(("video", format!("{base}/videos")));
            }
        }
        if gb(s, "search_query") {
            targets.push((if directos { "directo" } else { "video" }, format!("ytsearch5:{}", gs(s, "search_query"))));
        }

        let title_filter = Some(gs(s, "filtro_titulo")).filter(|f| !f.is_empty()).and_then(|f| re_i(&f));
        let mut options: Vec<Candidate> = vec![];
        for (kind, target) in &targets {
            let search = target.starts_with("ytsearch");
            if search && !options.is_empty() {
                break; // la búsqueda solo se usa si el canal no dio nada
            }
            let mut es = entries(target, if title_filter.is_some() { 30 } else { 6 });
            if let Some(f) = &title_filter {
                es.retain(|e| f.is_match(&gs(e, "title")));
                es.sort_by_key(|e| Reverse(gi(e, "view_count"))); // de lo nuevo, primero lo más visto
            }
            for e in &es {
                let Some(mut c) = to_candidate(e, s).filter(|c| !done.contains(&c.id)) else { continue };
                c.kind = kind.to_string();
                if *kind == "video" || search {
                    if c.upload_date.is_empty() {
                        c.upload_date = upload_date(&c.url);
                    }
                    if c.upload_date.is_empty() || c.upload_date < cutoff {
                        continue;
                    }
                }
                options.push(c);
                break;
            }
        }

        if options.is_empty() && gb(s, "grabar_en_vivo") && !base.is_empty() {
            // Sin videos nuevos: graba un tramo del directo que está al aire
            let live = entries(&format!("{base}/streams"), 5).into_iter().find(|e| {
                gs(e, "live_status") == "is_live" && title_filter.as_ref().is_none_or(|f| f.is_match(&gs(e, "title")))
            });
            if let Some(e) = live {
                let id = gs(&e, "id");
                options.push(Candidate {
                    id: format!("{id}-{}", Local::now().format("%m%d%H%M")),
                    title: gs(&e, "title"),
                    url: format!("https://www.youtube.com/watch?v={id}"),
                    streamer_id: gs(s, "id"),
                    streamer_name: name.clone(),
                    handle: gs(s, "handle"),
                    platform: "youtube".into(),
                    upload_date: today.clone(),
                    tags: strs(s, "tags"),
                    kind: "vivo".into(),
                    ..Default::default()
                });
            }
        }

        // Lo más nuevo entre el último directo y el último video
        options.sort_by_key(|c| Reverse(if c.upload_date.is_empty() { "00000000".into() } else { c.upload_date.clone() }));
        match options.into_iter().next() {
            Some(mut c) => {
                if c.upload_date.is_empty() {
                    c.upload_date = today.clone();
                }
                log.log(
                    "radar",
                    format!("Encontrado ({}, {}): {} — {} ({})", c.kind, c.upload_date, c.streamer_name, cut(&c.title, 60), c.id),
                );
                found.push(c);
            }
            None => log.log("radar", format!("Sin directos ni videos nuevos (últimos {max_age} días) para {name}.")),
        }
    }
    found.truncate(max);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_del_canal() {
        assert_eq!(channel_base("https://www.youtube.com/@Canal/streams/"), "https://www.youtube.com/@Canal");
        assert_eq!(channel_base("https://www.youtube.com/@Canal"), "https://www.youtube.com/@Canal");
    }

    #[test]
    fn descarta_en_vivo_y_cortos() {
        let s = json!({"id": "x", "name": "X"});
        assert!(to_candidate(&json!({"id": "a", "duration": 900, "live_status": "is_live"}), &s).is_none());
        assert!(to_candidate(&json!({"id": "a", "duration": 60}), &s).is_none());
        let c = to_candidate(&json!({"id": "a", "duration": 900, "upload_date": "20261201"}), &s).unwrap();
        assert_eq!((c.url.as_str(), c.handle.as_str()), ("https://www.youtube.com/watch?v=a", "@x"));
    }
}
