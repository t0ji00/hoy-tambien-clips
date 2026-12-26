//! El flujo completo: buscar, descargar, elegir momentos, editar y mandar a la cola.
use crate::config::*;
use crate::radar::Candidate;
use crate::util::*;
use crate::{campanas, clipper, downloader, editor, publisher, radar, sv};
use anyhow::{Result, anyhow};
use chrono::Local;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Default, Debug)]
pub struct Options {
    pub mode: String,
    pub url: String,
    pub file: String,
    pub streamer: String,
    pub filter: String,
    pub campaign: String,
    pub demo: bool,
    pub clean: bool,
    pub exclude_used: bool,
}

fn from_url(url: &str, streamer: &str) -> Candidate {
    let id = streamer.to_lowercase().replace(' ', "");
    Candidate {
        id: format!("url-{}", downloader::sha10(url)),
        title: format!("Importado de enlace ({streamer})"),
        url: url.into(),
        handle: format!("@{id}"),
        streamer_id: id,
        streamer_name: streamer.into(),
        platform: "url".into(),
        upload_date: Local::now().format("%Y%m%d").to_string(),
        tags: sv!["clips", "hoytambien"],
        ..Default::default()
    }
}

fn step(stage: &str, percent: Option<f64>, detail: &str, streamer: &str) {
    write_progress(Prog { active: true, stage, percent, detail, streamer, ..Default::default() });
}

fn done(log: &Logger, stage: &str, t: Instant) {
    log.log("sistema", format!("✓ {stage} ({:.1} s)", t.elapsed().as_secs_f64()));
}

/// Hashtags y texto que exige la marca; fuera los nuestros.
fn campaign_text(c: &mut clipper::Clip, camp: &Value) {
    let req = strs(camp, "hashtags");
    c.hashtags.retain(|t| t.to_lowercase() != "#hoytambien");
    clipper::require_tags(&mut c.hashtags, &req);
    c.hashtags.truncate(8);
    let base = if c.description.is_empty() { &c.title } else { &c.description };
    let base = base.split("\n\nCréditos:").next().unwrap_or("").to_string();
    c.description = clipper::with_missing(&base, &req).trim().to_string();
    let low = c.description.to_lowercase();
    let have: Vec<&str> = low.split_whitespace().collect();
    let extra = gs(camp, "caption_extra");
    let miss: Vec<&str> = extra.split_whitespace().filter(|t| !have.contains(&t.to_lowercase().as_str())).collect();
    if !miss.is_empty() {
        c.description = format!("{}\n{}", c.description, miss.join(" ")).trim().to_string();
    }
}

fn process(c: &Candidate, video: &Path, meta: &Value, s: &Settings, log: &Logger, o: &Options) -> Result<usize> {
    let who = c.streamer_name.as_str();
    if pause_file().exists() {
        log.log("sistema", "Ejecución detenida por archivo logs/PAUSA.");
        return Ok(0);
    }
    let out_dir = output().join(&c.id);
    // Un momento ya publicado no se repite al rehacer un video; con «Otros momentos», tampoco los que siguen en la cola
    let source = gs(meta, "source_video_id");
    let used: Vec<(f64, f64)> = load_queue()
        .iter()
        .filter(|i| {
            let id = gs(i, "stream_id");
            id == c.id || gs(i, "source_url") == c.url || (!source.is_empty() && id == source)
        })
        .filter(|i| o.exclude_used || (!o.clean && gs(i, "status") == "publicado"))
        .map(|i| (gf(i, "start"), gf(i, "end")))
        .collect();
    if o.clean {
        let n = publisher::purge_stream(&c.id, &out_dir)?;
        log.log("editor", format!("Limpiados {n} clip(s) antiguos antes de rehacer edición."));
    }

    let t = Instant::now();
    step("momentos", None, &format!("Analizando {who} (audio + Whisper + IA)..."), who);
    let mut clips = clipper::detect(video, meta, s, log, &used)?;
    if gb(meta, "campaign") {
        clips.iter_mut().for_each(|h| campaign_text(h, &meta["campaign"]));
    }
    step("momentos", Some(100.0), &format!("{} momento(s) detectado(s).", clips.len()), who);
    done(log, "momentos", t);

    let t = Instant::now();
    let n = clips.len();
    let pct = |i: usize| Some(i as f64 / n.max(1) as f64 * 100.0);
    let mut made = vec![];
    for (i, clip) in clips.iter().enumerate() {
        if pause_file().exists() {
            log.log("sistema", "Ejecución pausada durante el render.");
            break;
        }
        step("editor", pct(i), &format!("Renderizando clip {}/{n} de {who}...", i + 1), who);
        made.push(editor::render_clip(video, clip, &out_dir, meta, s, log)?);
        step("editor", pct(i + 1), &format!("Renderizado clip {}/{n} de {who}", i + 1), who);
    }
    done(log, "editor", t);

    let t = Instant::now();
    step("publicador", Some(100.0), &format!("Encolando {} clip(s) para revisión...", made.len()), who);
    publisher::enqueue(&made, s, log)?;
    done(log, "publicador", t);
    if !c.is_demo {
        let mut p = load_processed();
        let title = gsd(meta, "title", &c.title);
        p.insert(
            c.id.clone(),
            json!({"streamer": who, "title": title, "url": c.url, "clips": made.len(), "processed_at": now_iso()}),
        );
        save_processed(p)?;
    }
    Ok(made.len())
}

fn flow(o: &Options, s: &Settings, log: &Logger) -> Result<usize> {
    let mut streamer = o.streamer.clone();
    let mut camp = Value::Null;
    if !o.campaign.is_empty() {
        let c = campanas::for_clips(&o.campaign)
            .ok_or_else(|| anyhow!("No se encontró la campaña {} en Content Rewards.", o.campaign))?;
        if streamer.is_empty() {
            streamer = gsd(&c, "marca", &gs(&c, "nombre"));
        }
        log.log("radar", format!("Campaña Content Rewards: {} ({})", gs(&c, "nombre"), gs(&c, "marca")));
        camp = json!({});
        for k in [
            "id", "nombre", "marca", "descripcion", "hashtags", "plataformas", "cpm_max", "url", "brief", "logo", "caption_extra",
        ] {
            camp[k] = c.get(k).cloned().unwrap_or(Value::Null);
        }
    }
    let name = |d: &str| if streamer.is_empty() { d.to_string() } else { streamer.clone() };
    let t = Instant::now();
    let single = if o.mode == "file" && !o.file.is_empty() {
        let path = match o.file.strip_prefix("~/") {
            Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
            None => PathBuf::from(&o.file),
        };
        Some(downloader::import_local(&path, &name("Local"), log)?)
    } else if o.mode == "url" && !o.url.is_empty() {
        let mut c = from_url(&o.url, &name("Importado"));
        if !camp.is_null() {
            c.id = format!("cr-{}-{}", cut(&o.campaign, 8), c.id.trim_start_matches("url-"));
            c.tags = strs(&camp, "hashtags").iter().map(|t| t.trim_start_matches('#').to_string()).collect();
            if c.tags.is_empty() {
                c.tags = sv!["clips"];
            }
        }
        log.log("radar", format!("Enlace recibido: {}", o.url));
        let (v, m) = downloader::download_stream(&c, s, log)?;
        Some((c, v, m))
    } else {
        None
    };
    if let Some((c, video, mut meta)) = single {
        if !camp.is_null() {
            meta["campaign"] = camp;
        }
        done(log, "descarga", t);
        return process(&c, &video, &meta, s, log, o);
    }

    let filter = Some(o.filter.as_str()).filter(|f| !f.is_empty());
    let found = radar::find_streams(log, s.max_streams_per_run, filter, o.demo);
    step("radar", Some(100.0), &format!("Radar listo ({} directo(s)).", found.len()), "");
    done(log, "radar", t);
    if found.is_empty() {
        log.log("sistema", "No hay directos nuevos para procesar en esta corrida.");
    }
    let mut total = 0;
    let plain = Options::default();
    for c in &found {
        if pause_file().exists() {
            log.log("sistema", "Pausa detectada; fin de corrida.");
            break;
        }
        let t = Instant::now();
        let r = downloader::download_stream(c, s, log).and_then(|(v, m)| {
            done(log, "descarga", t);
            process(c, &v, &m, s, log, &plain)
        });
        match r {
            Ok(n) => total += n,
            Err(e) => {
                let e = e.to_string();
                let low = e.to_lowercase();
                if low.contains("will begin in") || low.contains("premiere") {
                    log.log("radar", format!("Omitido {}: el directo aún no comienza.", c.id));
                } else {
                    log.log("error", format!("Omitido {} ({}): {}", c.streamer_name, c.id, cut(&e, 220)));
                    radar::note_failure(&c.id);
                }
            }
        }
    }
    Ok(total)
}

pub fn run_pipeline(o: &Options) -> bool {
    let s = Settings::load();
    let log = Logger::new(logs().join(format!("{}.log", Local::now().format("%Y-%m-%d-%H%M%S"))));
    rm(&pause_file());
    HEAVY_LOW.store(low_power(), std::sync::atomic::Ordering::Relaxed);
    log.log("sistema", format!("Iniciando Hoy También Clips (modo={}, demo={})", o.mode, o.demo));
    let detail = "Buscando directos nuevos...";
    write_progress(Prog { active: true, stage: "radar", percent: Some(5.0), detail, reset: true, ..Default::default() });
    match flow(o, &s, &log) {
        Ok(n) => {
            log.log("sistema", format!("Listo: {n} clip(s) generados y enviados a revisión."));
            let detail = format!("Listo: {n} clip(s) generados.");
            write_progress(Prog { percent: Some(100.0), detail: &detail, ..Default::default() });
            true
        }
        Err(e) => {
            log.log("error", format!("Falló el flujo: {e}"));
            write_progress(Prog { detail: &format!("Error: {}", cut(&e.to_string(), 140)), ..Default::default() });
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texto_de_campana() {
        let mut c = clipper::Clip {
            title: "T".into(),
            description: "Hola\n\nCréditos: X (@x)\n#hoytambien".into(),
            hashtags: sv!["#hoytambien", "#a"],
            ..Default::default()
        };
        campaign_text(&mut c, &json!({"hashtags": ["#ad"], "caption_extra": "#ad @marca"}));
        assert_eq!(c.description, "Hola\n#ad\n@marca");
        assert_eq!(c.hashtags, ["#ad", "#a"]);
    }
}
