//! Agente 5: cola de revisión y publicación (modo prueba por defecto).
use crate::clipper::Clip;
use crate::config::*;
use crate::util::*;
use crate::{copyright, editor, effects, facebook, tiktok, youtube};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Duration, Local};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Copia todas las claves de `from` en `to`.
pub fn merge(to: &mut Value, from: &Value) {
    if let (Some(t), Some(f)) = (to.as_object_mut(), from.as_object()) {
        t.extend(f.clone());
    }
}

pub fn add_logs(clip: &mut Value, new: Vec<Value>) {
    match clip.get_mut("publish_log").and_then(Value::as_array_mut) {
        Some(a) => a.extend(new),
        None => clip["publish_log"] = json!(new),
    }
}

pub fn find_clip(id: &str) -> Result<Value> {
    load_queue().into_iter().find(|c| gs(c, "clip_id") == id).ok_or_else(|| anyhow!("Clip no encontrado: {id}"))
}

fn edit(id: &str, f: impl FnOnce(&mut Value)) -> Result<Value> {
    edit_clip(id, |c| {
        f(c);
        c["updated_at"] = json!(now_iso());
    })?
    .ok_or_else(|| anyhow!("Clip no encontrado: {id}"))
}

fn path_of(c: &Value, k: &str) -> Option<PathBuf> {
    Some(gs(c, k)).filter(|p| !p.is_empty()).map(PathBuf::from)
}

// --- Límite de YouTube ---------------------------------------------------------------

fn yt_state() -> PathBuf {
    logs().join("youtube_estado.json")
}

pub fn youtube_blocked() -> Option<DateTime<Local>> {
    parse_dt(&gs(&read_json(&yt_state())?, "blocked_until")).filter(|d| *d > Local::now())
}

/// Horas de espera si el error es un límite de YouTube.
fn youtube_limit(msg: &str) -> Option<i64> {
    let low = msg.to_lowercase();
    if low.contains("uploadlimitexceeded") || low.contains("exceeded the number of videos") {
        Some(24) // límite del canal
    } else if low.contains("quotaexceeded") || low.contains("exceeded your quota") {
        Some(12) // cuota diaria de la API
    } else {
        None
    }
}

fn on_youtube(c: &Value) -> bool {
    arr(c, "publish_log").iter().any(|l| gs(l, "platform") == "youtube" && gb(l, "ok"))
}

/// Clips publicados en otras redes que aún no llegaron a YouTube, los más nuevos primero.
pub fn youtube_pending() -> Vec<Value> {
    let rules = Rules::load();
    let mut out: Vec<Value> = load_queue()
        .into_iter()
        .filter(|c| {
            gs(c, "status") == "publicado"
                && !on_youtube(c)
                && arr(c, "publish_log").iter().any(|l| gs(l, "platform") == "youtube")
                && path_of(c, "video_path").is_some_and(|p| p.exists())
                && !rules.blocked(c).contains("youtube")
        })
        .collect();
    out.sort_by_key(|c| std::cmp::Reverse(gs(c, "created_at")));
    out
}

/// Sube a YouTube unos pocos pendientes; se detiene si YouTube pone límite.
pub fn retry_youtube(s: &Settings, log: &Logger, max: usize) -> Value {
    if !s.publish_platforms.iter().any(|p| p == "youtube") || s.publish_dry_run {
        return json!({"subidos": 0, "pendientes": 0, "bloqueado_hasta": ""});
    }
    let pend = youtube_pending();
    let mut done = 0;
    for c in pend.iter().take(max) {
        if youtube_blocked().is_some() {
            break;
        }
        let id = gs(c, "clip_id");
        match publish(&id, s, log, Some(&["youtube"])) {
            Ok(r) if on_youtube(&r) => {
                done += 1;
                log.log("publicador", format!("✓ YouTube (pendiente) subido: {id}"));
            }
            Ok(_) => {}
            Err(e) => log.log("error", format!("YouTube no subió {id}: {e}")),
        }
    }
    json!({
        "subidos": done, "pendientes": pend.len() - done,
        "bloqueado_hasta": youtube_blocked().map(|b| b.format("%Y-%m-%dT%H:%M").to_string()).unwrap_or_default(),
    })
}

// --- Cola ------------------------------------------------------------------------------

/// Agrega clips nuevos a la cola sin duplicar; con la auto-subida activa los publica.
pub fn enqueue(records: &[Value], s: &Settings, log: &Logger) -> Result<usize> {
    let mut added = 0;
    {
        let _g = lock_queue();
        let mut q = load_queue();
        let mut ids: BTreeSet<String> = q.iter().map(|c| gs(c, "clip_id")).collect();
        for r in records {
            if !ids.insert(gs(r, "clip_id")) {
                continue;
            }
            let ready = !gb(r, "campaign") && !gb(r, "solo_volumen") && (s.auto_publish || !s.require_approval);
            let mut c = r.clone();
            merge(
                &mut c,
                &json!({
                    "created_at": now_iso(), "publish_log": [],
                    "status": if ready { "aprobado" } else { "pendiente_revision" },
                }),
            );
            q.insert(0, c);
            added += 1;
        }
        save_queue(&q)?;
    }
    log.log("publicador", format!("Encolados {added} clip(s) en la cola de revisión."));
    if env("HT_PILOTO") == "1" {
        log.log("publicador", "El piloto automático los sube en su próxima revisión.");
        return Ok(added);
    }
    if !s.auto_publish || added == 0 {
        return Ok(added);
    }
    log.log("publicador", format!("Auto-subida activa: publicando {added} clip(s) en {}...", s.publish_platforms.join(", ")));
    for r in records {
        let id = gs(r, "clip_id");
        if id.is_empty() || gb(r, "campaign") || gb(r, "solo_volumen") {
            continue; // los de campañas y los elegidos sin IA esperan aprobación
        }
        if held_for_music(r) {
            edit(&id, |c| c["status"] = json!("pendiente_revision"))?;
            log.log("publicador", format!("⚠ {id} retenido por alto riesgo de música con copyright (revisión manual)."));
            continue;
        }
        match publish(&id, s, log, None) {
            Ok(res) => {
                for p in &s.publish_platforms {
                    let Some(l) = arr(&res, "publish_log").iter().rev().find(|l| gs(l, "platform") == *p) else { continue };
                    if gb(l, "ok") && gb(l, "url") {
                        log.log("publicador", format!("✓ Publicado en {p}: {}", gs(l, "url")));
                    } else if gs(l, "mode") == "error" {
                        log.log("error", format!("No se pudo auto-subir {id} a {p}: {}", gs(l, "error")));
                    }
                }
            }
            Err(e) => log.log("error", format!("No se pudo auto-subir {id}: {e}")),
        }
    }
    let r = retry_youtube(s, log, 2);
    if gb(&r, "subidos") || gb(&r, "pendientes") {
        log.log("publicador", format!("YouTube pendientes: {} subido(s), quedan {}.", gi(&r, "subidos"), gi(&r, "pendientes")));
    }
    Ok(added)
}

pub fn held_for_music(clip: &Value) -> bool {
    env_bool("BLOCK_HIGH_COPYRIGHT", false) && gs(&clip["copyright_check"], "risk") == "alto"
}

// --- Dónde se puede publicar cada clip -----------------------------------------------------

/// Reparto por red: los canales con `"principal": true` en Facebook y TikTok; los demás en YouTube.
pub fn load_reparto() -> Value {
    let d = read_json(&config_dir().join("reparto.json")).unwrap_or(json!({}));
    let until = gs(&d, "hasta");
    let valid = until.is_empty() || Local::now().format("%Y-%m-%d").to_string() <= until;
    json!({"activo": gb(&d, "activo") && valid, "hasta": until})
}

pub fn save_reparto(on: bool) -> Result<Value> {
    write_json(&config_dir().join("reparto.json"), &json!({"activo": on, "hasta": load_reparto()["hasta"]}))?;
    Ok(load_reparto())
}

/// Reglas leídas una vez, para revisar muchos clips sin releer los archivos.
pub struct Rules {
    streamers: Vec<Value>,
    split: bool,
}

impl Rules {
    pub fn load() -> Rules {
        Rules { streamers: load_streamers(), split: gb(&load_reparto(), "activo") }
    }

    /// Redes donde el dueño del contenido no permite subirlo.
    /// En config/streamers.json, "excluir_redes" lista las redes vetadas de cada canal. Con el reparto activo,
    /// los que tienen "principal": true ocupan Facebook y TikTok y no van a YouTube.
    pub fn blocked(&self, clip: &Value) -> BTreeSet<String> {
        let id = gs(clip, "streamer_id");
        let mut out: BTreeSet<String> = self
            .streamers
            .iter()
            .filter(|s| gs(s, "id") == id)
            .flat_map(|s| strs(s, "excluir_redes"))
            .map(|p| p.to_lowercase())
            .collect();
        if self.streamers.iter().any(|s| gs(s, "id") == id && gb(s, "principal")) {
            if self.split {
                out.insert("youtube".into());
            }
        } else if !gb(clip, "campaign") && self.split {
            out.extend(["facebook".into(), "tiktok".into()]); // quedan para los canales principales
        }
        out
    }
}

fn targets(clip: &Value, s: &Settings, log: &Logger, only: Option<&[&str]>) -> Result<Vec<String>> {
    let mut plats: Vec<String> = match only {
        Some(o) => o.iter().map(|p| p.to_string()).collect(),
        None => s.publish_platforms.clone(),
    };
    if only.is_none() {
        if !s.publish_dry_run {
            // Una red desconectada se omite en vez de dar error en cada clip
            plats.retain(|p| match p.as_str() {
                "facebook" => facebook::credentials().is_some(),
                "youtube" => youtube::connected(),
                _ => true,
            });
        }
        if tiktok::active() {
            plats.push("tiktok".into());
        }
    }
    let no = Rules::load().blocked(clip);
    if plats.iter().any(|p| no.contains(p)) {
        plats.retain(|p| !no.contains(p));
        let list: Vec<&str> = no.iter().map(String::as_str).collect();
        log.log("publicador", format!("{}: no se sube a {} (su dueño no lo permite).", gs(clip, "clip_id"), list.join(", ")));
    }
    if plats.is_empty() {
        bail!("No hay ninguna red activa que permita este clip. Revisa Conexiones.");
    }
    if gb(clip, "campaign") && only.is_none() {
        // Solo donde la campaña paga y nosotros podemos subir en automático
        let pays = strs(&clip["campaign"], "plataformas");
        plats.retain(|p| p != "facebook" && pays.contains(p));
        if plats.is_empty() {
            bail!(
                "Esta campaña no paga en las redes conectadas. Descarga el clip y súbelo a tu TikTok/Instagram, \
                 y regístralo en la campaña en menos de 30 minutos."
            );
        }
    }
    Ok(plats)
}

// --- Publicar ---------------------------------------------------------------------------------

fn to_facebook(clip: &Value, video: &Path, desc: &str, log: &Logger) -> Result<Value> {
    let mut res = facebook::publish(video, path_of(clip, "cover_path").filter(|p| p.exists()).as_deref(), desc, log)?;
    if env_not_off("AUTO_DEBATE_COMMENT") && !gb(clip, "campaign") {
        let q = gsd(clip, "debate_question", "¿Qué opinas de lo que pasó aquí? Te leo abajo.");
        if let Some((_, token)) = facebook::credentials() {
            let r = facebook::post(&format!("{}/comments", gs(&res, "id")), &token, &[("message", q.trim())]);
            res["debate_comment_ok"] = json!(r.is_ok());
        }
    }
    Ok(res)
}

/// Publica un clip aprobado en las redes activas.
pub fn publish(id: &str, s: &Settings, log: &Logger, only: Option<&[&str]>) -> Result<Value> {
    let clip = find_clip(id)?;
    if s.require_approval && !["aprobado", "programado", "publicado_prueba", "publicado"].contains(&gs(&clip, "status").as_str()) {
        bail!("El clip debe aprobarse antes de publicarse.");
    }
    let now = now_iso();
    let plats = targets(&clip, s, log, only)?;
    let video = PathBuf::from(gs(&clip, "video_path"));
    let title = gsd(&clip, "title", "Clip Hoy También");
    let desc = gsd(&clip, "description", &title);
    let mut results = vec![];
    let mut errors = vec![];
    let mut live = false;
    for p in &plats {
        let mut entry = json!({"platform": p, "mode": "live", "ok": true});
        let fail = |mode: &str, msg: String| json!({"mode": mode, "ok": false, "error": msg});
        let extra = if s.publish_dry_run {
            json!({"mode": "dry_run"})
        } else {
            match p.as_str() {
                "facebook" => to_facebook(&clip, &video, &desc, log).unwrap_or_else(|e| {
                    errors.push(format!("Facebook: {e}"));
                    fail("error", e.to_string())
                }),
                "youtube" => {
                    if let Some(b) = youtube_blocked() {
                        let msg = format!("YouTube puso límite de subidas; se reintentará después de {}.", b.format("%d/%m %H:%M"));
                        log.log("publicador", format!("{id}: {msg}"));
                        fail("pendiente", msg)
                    } else {
                        let tags = strs(&clip, "hashtags");
                        youtube::publish(&video, &title, &desc, &tags, &s.youtube_privacy, log).unwrap_or_else(|e| {
                            let mut msg = e.to_string();
                            if let Some(h) = youtube_limit(&msg) {
                                let until = iso(Local::now() + Duration::hours(h));
                                let _ = write_json(&yt_state(), &json!({"blocked_until": until, "reason": cut(&msg, 300)}));
                                msg = format!(
                                    "YouTube no deja subir más videos por ahora (límite del canal). Queda pendiente y se reintenta en ~{h} h."
                                );
                            }
                            errors.push(format!("YouTube: {msg}"));
                            fail("error", msg)
                        })
                    }
                }
                "tiktok" => {
                    if arr(&clip, "publish_log").iter().any(|l| gs(l, "platform") == "tiktok" && gb(l, "ok")) {
                        continue; // ya está en TikTok
                    }
                    tiktok::publish(&video, &clip).unwrap_or_else(|e| {
                        errors.push(format!("TikTok: {e}"));
                        // Fallo de la cuenta o de la red: queda pendiente y el piloto lo reintenta
                        fail(if tiktok::is_account(&e) { "pendiente" } else { "error" }, e.to_string())
                    })
                }
                _ => json!({"mode": "pending_credentials", "ok": false, "message": format!("Plataforma no activa todavía ({p}).")}),
            }
        };
        merge(&mut entry, &extra);
        entry["at"] = json!(now);
        live |= gs(&entry, "mode") == "live" && gb(&entry, "ok");
        results.push(entry);
    }

    let paid = gb(&clip, "campaign") && results.iter().any(|r| gb(r, "ok") && gb(r, "url"));
    let out = edit(id, |c| {
        if s.publish_dry_run {
            c["status"] = json!("publicado_prueba");
        } else if live {
            c["status"] = json!("publicado");
        }
        if only.is_none() {
            c["platforms"] = json!(plats);
        }
        add_logs(c, results);
        if paid {
            c["campaign_submit_before"] = json!(iso(Local::now() + Duration::minutes(30)));
            c["campaign_submitted"] = json!(false);
        }
    })?;
    log.log("publicador", format!("Clip {id} procesado en modo {}.", if s.publish_dry_run { "prueba (dry-run)" } else { "real" }));
    if !s.publish_dry_run && !live && !errors.is_empty() {
        bail!(errors.join(" | "));
    }
    Ok(out)
}

// --- Borrar ------------------------------------------------------------------------------------

fn delete_files(c: &Value) {
    for k in ["video_path", "cover_path", "srt_path"] {
        if let Some(p) = path_of(c, k) {
            rm(&p);
            if k == "video_path" {
                rm(&p.with_extension("json"));
            }
        }
    }
}

fn remove_where(f: impl Fn(&Value) -> bool) -> Result<usize> {
    let _g = lock_queue();
    let (gone, kept): (Vec<Value>, Vec<Value>) = load_queue().into_iter().partition(f);
    if !gone.is_empty() {
        save_queue(&kept)?;
        gone.iter().for_each(delete_files);
    }
    Ok(gone.len())
}

pub fn delete(id: &str) -> Result<Value> {
    if remove_where(|c| gs(c, "clip_id") == id)? == 0 {
        bail!("Clip no encontrado: {id}");
    }
    Ok(json!({"deleted": id}))
}

/// Borra los clips anteriores de un directo antes de rehacer la edición.
pub fn purge_stream(stream_id: &str, out_dir: &Path) -> Result<usize> {
    let n = remove_where(|c| gs(c, "stream_id") == stream_id)?;
    ls(out_dir).iter().filter(|f| fname(f).starts_with("clip_")).for_each(|f| rm(f));
    Ok(n)
}

// --- Re-editar -------------------------------------------------------------------------------------

/// Video original de un clip, aunque la cola guarde la dirección de internet.
pub fn source_path(clip: &Value) -> Option<PathBuf> {
    let src = gs(clip, "source_url");
    if !src.starts_with("http") && Path::new(&src).is_file() {
        return Some(src.into());
    }
    let id = gs(clip, "stream_id");
    if id.is_empty() {
        return None;
    }
    for dir in ls(&downloads()).into_iter().filter(|d| d.is_dir()) {
        let m = read_json(&dir.join("metadata.json")).unwrap_or(json!({}));
        let (vid, name) = (gs(&m, "id"), fname(&dir));
        if vid == id || name == id || name.ends_with(&format!("_{id}")) || (!vid.is_empty() && id.ends_with(&vid)) {
            let found = [path_of(&m, "video_path"), Some(dir.join("source.mp4"))].into_iter().flatten().find(|p| p.is_file());
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

fn or(v: f64, d: f64) -> f64 {
    if v == 0.0 { d } else { v }
}

/// Guarda zoom, énfasis y diseño de un clip.
pub fn save_effects(id: &str, raw: &Value, whole_stream: bool) -> Result<Value> {
    let _g = lock_queue();
    let mut q = load_queue();
    let i = q.iter().position(|c| gs(c, "clip_id") == id).ok_or_else(|| anyhow!("Clip no encontrado: {id}"))?;
    let d = gf(&q[i], "end") - gf(&q[i], "start");
    let fx = effects::normalize(raw, if d > 0.0 { d } else { or(gf(&q[i], "duration"), 60.0) });
    q[i]["effects"] = fx.clone();
    q[i]["updated_at"] = json!(now_iso());
    if gb(&fx, "cam") && gs(&fx, "layout") != "normal" {
        effects::save_cam(&gs(&q[i], "streamer_id"), &fx["cam"], "manual");
    }
    let stream = gs(&q[i], "stream_id");
    if whole_stream {
        for (j, c) in q.iter_mut().enumerate() {
            if j == i || gs(c, "stream_id") != stream {
                continue;
            }
            let mut other = c.get("effects").filter(|e| e.is_object()).cloned().unwrap_or(json!({}));
            other["layout"] = fx["layout"].clone();
            other["cam"] = fx["cam"].clone();
            c["effects"] = effects::normalize(&other, or(gf(c, "duration"), 60.0));
        }
    }
    save_queue(&q)?;
    Ok(q[i].clone())
}

/// Vuelve a crear un clip desde el video original con los ajustes actuales.
pub fn reedit(id: &str, s: &Settings) -> Result<Value> {
    let t = find_clip(id)?;
    let source = source_path(&t)
        .context("No se encontró el directo descargado de este clip. Vuelve a descargarlo para poder re-editarlo.")?;
    let video = PathBuf::from(gs(&t, "video_path"));
    let dir = video.parent().filter(|p| !p.as_os_str().is_empty()).context("El clip no tiene carpeta de salida.")?;
    let get = |k: &str, d: f64| t.get(k).and_then(num).unwrap_or(d);
    let clip = Clip {
        index: stem(&video).rsplit('_').next().and_then(|n| n.parse().ok()).unwrap_or(1),
        start: get("start", 0.0),
        end: get("end", 28.0),
        // La duración guardada incluye la pantalla final: el corte se calcula con inicio y fin
        duration: Some(round(get("end", 28.0) - get("start", 0.0), 2)).filter(|d| *d > 0.0).unwrap_or(get("duration", 28.0)),
        score: get("score", 8.0),
        title: gs(&t, "title"),
        description: gs(&t, "description"),
        hashtags: strs(&t, "hashtags"),
        intro_voice: gsd(&t, "intro_voice", &gs(&t, "title")),
        hook_style: gsd(&t, "hook_style", "intriga"),
        debate_question: gs(&t, "debate_question"),
        segs: None,
        by_volume: false,
    };
    let meta = json!({
        "id": gs(&t, "stream_id"), "streamer_id": gs(&t, "streamer_id"), "streamer_name": gs(&t, "streamer_name"),
        "handle": gsd(&t, "handle", "@mi_canal"), "title": gs(&t, "source_title"), "url": gs(&t, "source_url"),
        "effects": t["effects"], "campaign": t["campaign"],
    });
    let r = editor::render_clip(&source, &clip, dir, &meta, s, &Logger::new(logs().join("reedit.log")))?;
    edit(id, |c| {
        for k in ["video_path", "cover_path", "srt_path", "hook_style", "debate_question", "copyright_check"] {
            c[k] = r[k].clone();
        }
    })
}

/// Acción desde el panel sobre un clip.
pub fn action(id: &str, what: &str, s: &Settings) -> Result<Value> {
    let quiet = Logger::quiet();
    let what = what.trim().to_lowercase();
    let status = match what.as_str() {
        "publicar" => return publish(id, s, &quiet, None),
        "eliminar" => return delete(id),
        "re_editar" => return reedit(id, s),
        "nueva_miniatura" => {
            let c = find_clip(id)?;
            let video = path_of(&c, "video_path").filter(|p| p.is_file()).context("No se encontró el archivo de video del clip.")?;
            let cover = path_of(&c, "cover_path").unwrap_or_else(|| video.with_file_name(format!("{}_portada.jpg", stem(&video))));
            if !editor::expressive_cover(&video, &gs(&c, "title"), &cover, &quiet) {
                bail!("No se pudo regenerar la miniatura.");
            }
            return edit(id, |c| c["cover_path"] = json!(ps(&cover)));
        }
        "revisar_audio" => {
            let c = find_clip(id)?;
            let r = copyright::analyze(Path::new(&gs(&c, "video_path")), path_of(&c, "srt_path").as_deref());
            return edit(id, |c| c["copyright_check"] = r);
        }
        "registrado_campana" => {
            return edit(id, |c| {
                c["campaign_submitted"] = json!(true);
                c["campaign_submitted_at"] = json!(now_iso());
            });
        }
        "aprobar" => "aprobado",
        "descartar" => "descartado",
        "restaurar" => "pendiente_revision",
        "programar" => "programado",
        "marcar_subido" => "publicado",
        _ => bail!("Acción no válida: {what}"),
    };
    edit(id, |c| c["status"] = json!(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redes_permitidas() {
        let r = Rules { streamers: vec![json!({"id": "x", "excluir_redes": ["TikTok"]}), json!({"id": "p", "principal": true})], split: true };
        let b = |c: Value| r.blocked(&c).into_iter().collect::<Vec<_>>().join(",");
        assert_eq!(b(json!({"streamer_id": "p"})), "youtube");
        assert_eq!(b(json!({"streamer_id": "y"})), "facebook,tiktok");
        assert_eq!(b(json!({"streamer_id": "x", "campaign": {"id": 1}})), "tiktok");
    }

    #[test]
    fn limites_de_youtube() {
        assert_eq!(youtube_limit("YouTube HTTP 400: x [uploadLimitExceeded]"), Some(24));
        assert_eq!(youtube_limit("... [quotaExceeded]"), Some(12));
        assert_eq!(youtube_limit("otro"), None);
    }
}
