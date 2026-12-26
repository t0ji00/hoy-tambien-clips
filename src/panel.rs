//! Panel web local (http://localhost:8770). Solo escucha en esta Mac; desde el teléfono entra por la red privada de Tailscale.
use crate::config::*;
use crate::util::*;
use crate::{
    campanas, comunidad, conexiones, downloader, effects, facebook, horario, http, llm, piloto, publisher, radar, re, sv, tiktok,
    voice, whisper, youtube,
};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

// --- Tareas ------------------------------------------------------------------------------

struct Job {
    child: Child,
    label: String,
    mode: String,
    args: Vec<String>,
    started: f64,
}

impl Job {
    /// None mientras siga viva; si no, el código de salida.
    fn exit(&mut self) -> Option<i32> {
        use std::os::unix::process::ExitStatusExt;
        match self.child.try_wait() {
            Ok(None) => None,
            Ok(Some(s)) => Some(s.code().unwrap_or(-s.signal().unwrap_or(1))),
            Err(_) => Some(-1),
        }
    }
}

static JOBS: LazyLock<Mutex<HashMap<String, Job>>> = LazyLock::new(Default::default);

fn jobs() -> MutexGuard<'static, HashMap<String, Job>> {
    JOBS.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn is_running() -> bool {
    jobs().values_mut().any(|j| j.exit().is_none())
}

/// Detiene una tarea y lo que tenga abierto (descarga o edición).
pub fn terminate(pid: u32) {
    let group = run(&mut args("kill", &sv!["-TERM", "--", format!("-{pid}")]), None, 5);
    if !group.is_ok_and(|o| o.ok) {
        let _ = run(&mut args("kill", &sv!["-TERM", pid]), None, 5);
    }
}

fn job_file(id: &str) -> PathBuf {
    jobs_dir().join(format!("{id}.json"))
}

fn valid_job(id: &str) -> bool {
    re!(r"^[A-Za-z0-9_-]{1,40}$").is_match(id)
}

/// Arranca este mismo programa en modo tarea.
fn spawn(id: &str, label: &str, mode: &str, a: Vec<String>, auto: bool) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let mut c = Command::new(std::env::current_exe()?);
    c.args(&a).current_dir(&*ROOT).env("HT_ROOT", &*ROOT).env("HT_JOB_ID", id).process_group(0);
    if auto {
        c.env("HT_PILOTO", "1").env("MAX_STREAMS_PER_RUN", "1");
    }
    let child = c.spawn()?;
    // La Mac no se duerme sola mientras dura la tarea
    if let Ok(mut k) = Command::new("caffeinate").args(["-i", "-w", &child.id().to_string()]).spawn() {
        std::thread::spawn(move || k.wait());
    }
    jobs().insert(id.into(), Job { child, label: label.into(), mode: mode.into(), args: a, started: epoch() });
    Ok(())
}

pub fn launch(body: &Value) -> Result<(String, String)> {
    let get = |k: &str| gs(body, k).trim().to_string();
    let mode = Some(get("mode")).filter(|m| !m.is_empty()).unwrap_or("auto".into());
    if !["auto", "url", "file"].contains(&mode.as_str()) {
        bail!("Modo no válido: {mode}");
    }
    let mut a = sv!["--mode", mode];
    let mut label = "Búsqueda automática".to_string();
    let who = |d: &str| Some(get("streamer")).filter(|s| !s.is_empty()).unwrap_or(d.into());
    if gb(body, "demo") {
        a.push("--demo".into());
        label = "Prueba demo".into();
    }
    if mode == "url" && gb(body, "url") {
        if !get("url").starts_with("http") {
            bail!("El enlace no es válido.");
        }
        a.extend(sv!["--url", get("url")]);
        label = format!("Enlace · {}", who("Importado"));
    }
    if mode == "file" && gb(body, "file") {
        a.extend(sv!["--file", get("file")]);
        let kind = if gb(body, "exclude_used") {
            "Otros momentos"
        } else if gb(body, "clean") {
            "Rehacer (limpiar)"
        } else {
            "Rehacer edición"
        };
        label = format!("{kind} · {}", who("Local"));
    }
    for (k, flag) in [("streamer", "--streamer"), ("filter", "--filter"), ("campaign", "--campaign")] {
        if gb(body, k) {
            a.extend(sv![flag, get(k)]);
        }
    }
    for (k, flag) in [("clean", "--clean"), ("exclude_used", "--exclude-used")] {
        if gb(body, k) {
            a.push(flag.into());
        }
    }
    if gb(body, "campaign") {
        label = format!("Campaña · {}", who("Content Rewards"));
    }
    let auto = gb(body, "piloto");
    if auto {
        label = format!("Piloto · {label}");
    }
    rm(&pause_file());
    let id: String = random::<4>()?.iter().map(|b| format!("{b:02x}")).collect();
    let info = json!({
        "job_id": id, "label": label, "mode": mode, "cmd": a, "active": true,
        "stage": if mode == "auto" { "radar" } else { "descarga" }, "percent": 0.0, "detail": "Iniciando...",
        "stage_percents": zero_stages(), "updated_at": now_iso(),
    });
    write_json(&job_file(&id), &info)?;
    if let Err(e) = spawn(&id, &label, &mode, a, auto) {
        rm(&job_file(&id));
        return Err(e);
    }
    Ok((id, label))
}

/// Opciones de una tarea guardada, también si la guardó la versión en Python.
fn saved_args(cmd: &[String]) -> Vec<String> {
    let from = cmd.iter().position(|x| x == "--mode").unwrap_or(cmd.len());
    if from == cmd.len() { sv!["--mode", "auto"] } else { cmd[from..].to_vec() }
}

fn resume(id: &str) -> Reply {
    if !valid_job(id) {
        return err(400, "Falta job_id");
    }
    let mut p = read_json(&job_file(id)).filter(Value::is_object).unwrap_or(json!({}));
    let (mut label, mut mode) = (gsd(&p, "label", &format!("Tarea {id}")), gsd(&p, "mode", "auto"));
    let mut a = saved_args(&strs(&p, "cmd"));
    if let Some(j) = jobs().get_mut(id) {
        if j.exit().is_none() {
            return err(409, "La tarea ya está en ejecución.");
        }
        (label, mode, a) = (j.label.clone(), j.mode.clone(), j.args.clone());
    }
    rm(&pause_file());
    publisher::merge(
        &mut p,
        &json!({"active": true, "cmd": a, "label": label, "mode": mode, "detail": "Reanudando...", "updated_at": now_iso()}),
    );
    write_json(&job_file(id), &p)?;
    // Una tarea del piloto sigue siendo del piloto: no publica por su cuenta
    spawn(id, &label, &mode, a, label.starts_with("Piloto · "))?;
    ok(json!({"ok": true, "resumed": true, "job_id": id}))
}

fn jobs_snapshot() -> Vec<Value> {
    let item = |id: &str, p: &Value, extra: Value| {
        let mut v = json!({
            "job_id": id, "stage": gs(p, "stage"), "percent": p["percent"], "detail": gs(p, "detail"), "speed": "", "eta": "",
            "streamer": gs(p, "streamer"), "updated_at": gs(p, "updated_at"),
            "stage_percents": if gb(p, "stage_percents") { p["stage_percents"].clone() } else { zero_stages() },
        });
        publisher::merge(&mut v, &extra);
        v
    };
    let mut out = vec![];
    let mut seen = BTreeSet::new();
    {
        let mut all = jobs();
        let mut list: Vec<(&String, &mut Job)> = all.iter_mut().collect();
        list.sort_by(|a, b| b.1.started.total_cmp(&a.1.started));
        for (id, j) in list {
            seen.insert(id.clone());
            let p = read_json(&job_file(id)).unwrap_or(json!({}));
            let rc = j.exit();
            let (stage, detail) = match rc {
                None => ("radar", "Iniciando..."),
                Some(0) => ("", "Completado"),
                _ => ("", "Detenido / Error"),
            };
            out.push(item(
                id,
                &p,
                json!({
                    "label": j.label, "mode": j.mode, "active": rc.is_none(), "rc": rc, "stage": gsd(&p, "stage", stage),
                    "detail": gsd(&p, "detail", detail), "speed": gs(&p, "speed"), "eta": gs(&p, "eta"),
                }),
            ));
        }
    }
    // Tareas de antes de reiniciar el panel
    let mut files: Vec<PathBuf> = ls(&jobs_dir()).into_iter().filter(|f| ext(f) == "json" && !fname(f).starts_with('.')).collect();
    files.sort_by(|a, b| mtime(b).total_cmp(&mtime(a)));
    for f in files.iter().take(10) {
        let id = stem(f);
        let Some(p) = read_json(f).filter(|_| !seen.contains(&id)) else { continue };
        let was = gb(&p, "active");
        let live = was && alive_elsewhere(&p);
        let note = if was && !live { " (interrumpida)" } else { "" };
        out.push(item(
            &id,
            &p,
            json!({
                "label": gsd(&p, "streamer", &format!("Tarea {id}")), "mode": "history", "active": live,
                "rc": if live { None } else { Some(if was { -1 } else { 0 }) }, "cmd": strs(&p, "cmd"),
                "detail": gs(&p, "detail") + note,
            }),
        ));
    }
    out
}

/// Tarea lanzada antes de reiniciar el panel que sigue trabajando.
fn alive_elsewhere(p: &Value) -> bool {
    parse_dt(&gs(p, "updated_at")).is_some_and(|d| epoch() - (d.timestamp() as f64) < 5400.0)
        && gs(&read_progress(), "job_id") == gs(p, "job_id")
        && !piloto::running_pids().is_empty()
}

// --- Respuestas ----------------------------------------------------------------------------

type Reply = Result<(u16, Value)>;

fn ok(v: Value) -> Reply {
    Ok((200, v))
}
fn err(code: u16, msg: impl std::fmt::Display) -> Reply {
    Ok((code, json!({"ok": false, "error": msg.to_string()})))
}
/// Resultado de una acción: `{ok: true, ...}` o el error con código 400.
fn done(r: Result<Value>) -> Reply {
    match r {
        Ok(v) => {
            let mut o = json!({"ok": true});
            publisher::merge(&mut o, &v);
            ok(o)
        }
        Err(e) => err(400, cut(&e.to_string(), 400)),
    }
}

fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k, v).unwrap_or_else(|_| Header::from_bytes("X-Panel", "1").unwrap())
}

fn head(rq: &Request, name: &str) -> String {
    rq.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.to_string()).unwrap_or_default()
}

fn send(rq: Request, code: u16, ctype: &str, data: Vec<u8>, extra: &[(&str, &str)]) {
    let mut r = Response::from_data(data).with_status_code(code).with_chunked_threshold(usize::MAX);
    r.add_header(header("Content-Type", ctype));
    extra.iter().for_each(|(k, v)| r.add_header(header(k, v)));
    let _ = rq.respond(r);
}

fn send_json(rq: Request, code: u16, v: &Value) {
    send(rq, code, "application/json; charset=utf-8", v.to_string().into_bytes(), &[]);
}

fn not_found(rq: Request) {
    send(rq, 404, "text/plain; charset=utf-8", "No encontrado".into(), &[]);
}

/// Primer y último byte pedidos. None si el rango no es válido.
fn byte_range(h: &str, size: u64) -> Option<(u64, u64)> {
    let (a, b) = h.strip_prefix("bytes=")?.split_once('-')?;
    let (start, end) = if a.is_empty() {
        (size.saturating_sub(b.parse().ok()?), size.checked_sub(1)?)
    } else {
        (a.parse().ok()?, if b.is_empty() { u64::MAX } else { b.parse().ok()? })
    };
    // Directos de varias horas: se entregan por partes
    let end = end.min(size.checked_sub(1)?).min(start.saturating_add((8 << 20) - 1));
    (start <= end).then_some((start, end))
}

fn serve_file(rq: Request, rel: &str, base: &Path) {
    let base = resolve(base);
    let path = std::fs::canonicalize(base.join(http::unquote(rel))).ok().filter(|p| p.starts_with(&base) && p.is_file());
    let Some((path, mut f)) = path.and_then(|p| Some((p.clone(), std::fs::File::open(p).ok()?))) else {
        return not_found(rq);
    };
    let ctype = match ext(&path).as_str() {
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "json" => "application/json",
        "srt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    };
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let want = head(&rq, "Range");
    let mut h = vec![header("Content-Type", ctype), header("Accept-Ranges", "bytes")];
    let (code, start, len) = if want.is_empty() {
        (200, 0, size)
    } else if let Some((a, b)) = byte_range(&want, size) {
        h.push(header("Content-Range", &format!("bytes {a}-{b}/{size}")));
        (206, a, b - a + 1)
    } else {
        return send(rq, 416, "text/plain", vec![], &[("Content-Range", &format!("bytes */{size}"))]);
    };
    if f.seek(SeekFrom::Start(start)).is_err() {
        return not_found(rq);
    }
    let r = Response::new(StatusCode(code), h, f.take(len), Some(len as usize), None).with_chunked_threshold(usize::MAX);
    let _ = rq.respond(r);
}

// --- Consultas -----------------------------------------------------------------------------

/// Último registro: nombre, eventos y estado de cada etapa.
fn latest_log() -> (Value, Vec<Value>, HashMap<&'static str, &'static str>) {
    let mut st: HashMap<&str, &str> = STAGES.iter().map(|s| (*s, "idle")).collect();
    let newest = ls(&logs()).into_iter().filter(|p| ext(p) == "log").max_by(|a, b| mtime(a).total_cmp(&mtime(b)));
    let Some(path) = newest else { return (Value::Null, vec![], st) };
    let busy = is_running();
    let mut ev = vec![];
    for line in read_lossy(&path).unwrap_or_default().lines() {
        let Some(c) = re!(r"^(\d\d:\d\d:\d\d)\s+(\S+)\s+(.*)$").captures(line) else { continue };
        let (who, msg) = (&c[2], &c[3]);
        ev.push(json!({"time": &c[1], "who": who, "msg": msg}));
        if let Some(s) = st.get_mut(who).filter(|s| **s != "done") {
            *s = if busy { "running" } else { "done" };
        }
        if let Some(rest) = msg.strip_prefix("✓ ").filter(|_| who == "sistema") {
            if let Some(s) = st.get_mut(rest.split(' ').next().unwrap_or("")) {
                *s = "done";
            }
        }
    }
    let from = ev.len().saturating_sub(60);
    (json!(fname(&path)), ev.split_off(from), st)
}

fn status() -> Value {
    let s = Settings::load();
    let (log_file, events, mut stages) = latest_log();
    let jobs = jobs_snapshot();
    let progress = read_progress();
    let running = is_running() || gb(&progress, "active");
    let mut pc: HashMap<&str, f64> = STAGES.iter().map(|x| (*x, 0.0)).collect();
    if running {
        let first = jobs.first();
        let stored = &first.unwrap_or(&progress)["stage_percents"];
        for x in STAGES {
            pc.insert(x, if stages[x] == "done" { 100.0 } else { gf(stored, x) });
        }
        let now = gs(first.filter(|j| gb(j, "active")).unwrap_or(&progress), "stage");
        if let Some(v) = stages.get_mut(now.as_str()) {
            *v = "running";
        }
    } else if stages["publicador"] == "done" {
        pc.values_mut().for_each(|v| *v = 100.0);
    } else {
        stages.values_mut().for_each(|v| *v = "idle");
    }
    let q = load_queue();
    let day = epoch() - 86400.0;
    let touched = |c: &Value| {
        let mut t = vec![gs(c, "updated_at"), gs(c, "created_at")];
        t.extend(arr(c, "publish_log").iter().map(|l| gs(l, "at")));
        t.iter().filter_map(|x| parse_dt(x)).any(|d| d.timestamp() as f64 >= day)
    };
    let n = |st: &[&str]| q.iter().filter(|c| st.contains(&gs(c, "status").as_str())).count();
    let by_stage = |f: &dyn Fn(&str) -> Value| Value::Object(STAGES.iter().map(|x| (x.to_string(), f(x))).collect());
    json!({
        "channel_name": s.channel_name, "channel_handle": s.channel_handle, "running": running, "jobs": jobs,
        "progress": progress,
        "stage_percents": by_stage(&|x| json!(pc[x])),
        "stages": by_stage(&|x| json!(stages[x])),
        "models": {
            "llm_backend": s.llm_backend, "agy_model": s.agy_model, "claude_model": s.claude_code_model,
            "gemini_model": s.gemini_model, "replies_ai": s.replies_ai, "backup_ai": s.backup_ai, "whisper_model": s.whisper_model,
            "voice_provider": if s.enable_voiceover { voice::provider() } else { "none".into() },
            "auto_publish": s.auto_publish, "auto_debate_comment": env_not_off("AUTO_DEBATE_COMMENT"),
            "block_high_copyright": env_bool("BLOCK_HIGH_COPYRIGHT", false),
        },
        "stage_order": STAGES, "log_file": log_file, "events": events,
        "counts": {
            "pendientes": n(&["pendiente_revision"]), "aprobados": n(&["aprobado", "programado"]),
            "publicados_prueba": n(&["publicado_prueba"]), "publicados": n(&["publicado", "publicado_prueba"]),
            "clips_24h": q.iter().filter(|c| touched(c)).count(), "total_clips": q.len(),
            "directos_procesados": load_processed().len(),
        },
        "tools": {
            "ffmpeg": find_bin("ffmpeg").is_some(), "yt_dlp": find_bin("yt-dlp").is_some(), "whisper": whisper::available(),
            "agy": llm::find_agy().is_some(), "claude": find_bin("claude").is_some(),
        },
        "facebook": facebook::status(), "youtube": youtube::status(), "dry_run": s.publish_dry_run,
        "platforms": s.publish_platforms, "clip_layout": s.clip_layout,
    })
}

fn downloaded() -> Value {
    let q = load_queue();
    let mut dirs: Vec<PathBuf> = ls(&downloads()).into_iter().filter(|p| p.is_dir()).collect();
    dirs.sort_by(|a, b| mtime(b).total_cmp(&mtime(a)));
    let mut out = vec![];
    for d in dirs {
        let Some(video) = downloader::find_source(&d) else { continue };
        let m = downloader::folder_meta(&d);
        let full = ps(&resolve(&video));
        let mut clips: BTreeSet<PathBuf> = BTreeSet::new();
        for o in [fname(&d), gs(&m, "id")] {
            let made = ls(&output().join(o)).into_iter().filter(|p| fname(p).starts_with("clip_") && ext(p) == "mp4");
            clips.extend(made.map(|p| resolve(&p)));
        }
        let queued = q.iter().filter(|c| gs(c, "source_url") == full).map(|c| gs(c, "video_path"));
        clips.extend(queued.filter(|p| !p.is_empty()).map(|p| resolve(Path::new(&p))));
        let mb = std::fs::metadata(&video).map(|x| x.len()).unwrap_or(0) as f64 / 1048576.0;
        out.push(json!({
            "id": fname(&d), "streamer_name": m["streamer_name"], "handle": m["handle"], "title": m["title"],
            "is_demo": m["is_demo"], "size_mb": round(mb, 1), "file_path": full, "clips_count": clips.len(),
        }));
    }
    json!({"downloads": out})
}

fn url_under(base: &Path, prefix: &str, p: &Path, version: bool) -> String {
    let full = resolve(p);
    let Ok(rel) = full.strip_prefix(resolve(base)) else { return String::new() };
    let rel: Vec<String> = rel.iter().map(|x| http::quote(&x.to_string_lossy())).collect();
    let v = if version { format!("?v={}", mtime(&full) as i64) } else { String::new() };
    format!("/{prefix}/{}{v}", rel.join("/"))
}

fn clips() -> Value {
    let cams = effects::load_cams();
    let mut sources: HashMap<(String, String), String> = HashMap::new();
    let list: Vec<Value> = load_queue()
        .into_iter()
        .map(|mut c| {
            for (k, u) in [("video_path", "video_url"), ("cover_path", "cover_url")] {
                let p = gs(&c, k);
                c[u] = json!(if p.is_empty() { String::new() } else { url_under(&output(), "media", Path::new(&p), true) });
            }
            // Muchos clips vienen del mismo directo: se busca una sola vez
            let key = (gs(&c, "source_url"), gs(&c, "stream_id"));
            let src = sources.entry(key).or_insert_with(|| {
                publisher::source_path(&c).map(|p| url_under(&downloads(), "source", &p, false)).unwrap_or_default()
            });
            c["source_media_url"] = json!(src);
            c["streamer_cam"] = cams.get(gs(&c, "streamer_id")).filter(|x| x.is_object()).cloned().unwrap_or_default();
            c
        })
        .collect();
    json!({"clips": list})
}

fn api_get(path: &str, query: &str) -> Option<Value> {
    Some(match path {
        "/api/estado" => status(),
        "/api/descargados" => downloaded(),
        "/api/streamers" => json!({"streamers": load_streamers()}),
        "/api/clips" => clips(),
        "/api/conexiones" => json!({"redes": conexiones::summary()}),
        "/api/comunidad" => {
            let v = query.split('&').find_map(|p| p.strip_prefix("refresh=")).unwrap_or("").to_lowercase();
            comunidad::data(["1", "true", "yes"].contains(&v.as_str()))
        }
        "/api/campanas" => {
            let (mut d, st) = (campanas::load(), campanas::load_state());
            for c in d.get_mut("campanas").and_then(Value::as_array_mut).into_iter().flatten() {
                c["material"] = json!(gs(st.get(gs(c, "id")).unwrap_or(&Value::Null), "material"));
            }
            d
        }
        "/api/campanas/tracker" => campanas::tracker(&load_queue()),
        "/api/horario" => {
            let (mut d, p) = (horario::analyze(None), piloto::summary());
            d["usar_horas_pico"] = p["usar_horas_pico"].clone();
            d["horas_pico"] = p["horas_pico"].clone();
            d
        }
        "/api/piloto" => piloto::summary(),
        "/api/fuentes" => {
            Settings::load();
            let (kinds, days) = radar::content_sources();
            json!({"fuentes": kinds.into_iter().collect::<Vec<_>>().join(","), "dias": days})
        }
        "/api/youtube/pendientes" => json!({
            "pendientes": publisher::youtube_pending().len(),
            "bloqueado_hasta": publisher::youtube_blocked().map(|b| b.format("%d/%m %I:%M %p").to_string()).unwrap_or_default(),
        }),
        _ => return None,
    })
}

// --- Órdenes ---------------------------------------------------------------------------------

fn streamers(action: &str, b: &Value) -> Reply {
    let mut list = load_streamers();
    let id = gs(b, "id").trim().to_string();
    match action {
        "toggle" => {
            let Some(s) = list.iter_mut().find(|s| gs(s, "id") == id) else { return err(404, "Streamer no encontrado") };
            s["enabled"] = json!(!gb(s, "enabled"));
        }
        "delete" => {
            let n = list.len();
            list.retain(|s| gs(s, "id") != id);
            if list.len() == n {
                return err(404, "Streamer no encontrado");
            }
        }
        _ => {
            let name = gs(b, "name").trim().to_string();
            if name.is_empty() {
                return err(400, "Falta el nombre del streamer");
            }
            let mut id: String = name.to_lowercase().chars().filter(char::is_ascii_alphanumeric).collect();
            if id.is_empty() {
                id = "streamer".into();
            }
            if list.iter().any(|s| gs(s, "id") == id) {
                return err(409, "Ese streamer ya existe");
            }
            let handle = gsd(b, "handle", &id);
            list.push(json!({
                "id": id, "name": name, "handle": format!("@{}", handle.trim().trim_start_matches('@')),
                "language": gsd(b, "language", "es"), "platforms": ["youtube", "twitch"],
                "search_query": gsd(b, "search_query", &format!("{name} directo completo")).trim(),
                "channel_url": gs(b, "channel_url").trim(), "enabled": true, "priority": 2, "tags": [id, "clips", "viral"],
            }));
        }
    }
    save_streamers(&list)?;
    ok(json!({"ok": true, "streamers": list}))
}

fn connect_youtube() -> Result<()> {
    let mut c = Command::new(std::env::current_exe()?).arg("youtube").env("HT_ROOT", &*ROOT).current_dir(&*ROOT).spawn()?;
    std::thread::spawn(move || c.wait());
    Ok(())
}

fn connection(action: &str, red: &str, b: &Value) -> Result<Value> {
    match (action, red) {
        ("comprobar", _) => return Ok(conexiones::check(red)),
        ("activar", "tiktok") => tiktok::set_active(gb(b, "activo"))?,
        ("activar", _) => {
            let mut p = Settings::load().publish_platforms;
            p.retain(|x| x != red);
            if gb(b, "activo") {
                p.push(red.into());
            }
            update_env_keys(&[("PUBLISH_PLATFORMS", p.join(","))])?;
        }
        ("desconectar", _) => {
            match red {
                "tiktok" => tiktok::disconnect()?,
                "youtube" => youtube::disconnect(),
                _ => update_env_keys(&[("META_PAGE_ACCESS_TOKEN", String::new())])?,
            }
            conexiones::check(red);
        }
        ("conectar", "youtube") => connect_youtube()?,
        ("conectar", "tiktok") => {
            tiktok::connect(&gs(b, "clave"))?;
            conexiones::check(red);
        }
        ("conectar", _) => {
            let page: String = gs(b, "pagina").chars().filter(char::is_ascii_digit).collect();
            let key = gs(b, "clave").trim().to_string();
            if page.is_empty() || key.is_empty() || key.contains(char::is_whitespace) {
                bail!("Falta el número de la página o la clave.");
            }
            facebook::get(&page, &key, &[("fields", "name")])?; // se guarda solo si funciona
            update_env_keys(&[("META_PAGE_ID", page), ("META_PAGE_ACCESS_TOKEN", key)])?;
            conexiones::check(red);
        }
        _ => bail!("Acción no válida"),
    }
    Ok(json!({"ok": true}))
}

/// ¿«motor:modelo» es una IA que se puede elegir?
fn valid_ai(spec: &str) -> bool {
    match spec.split_once(':') {
        Some(("claude_code", m)) => ["haiku", "sonnet", "opus"].contains(&m),
        Some(("gemini", m)) => m.starts_with("gemini-") && re!(r"^[a-z0-9._-]+$").is_match(m),
        Some(("agy", m)) => re!(r"^[a-z0-9._-]+$").is_match(m),
        _ => false,
    }
}

fn models(b: &Value) -> Reply {
    let low = |k: &str, d: &str| gsd(b, k, d).trim().to_lowercase();
    let backend = low("llm_backend", "agy");
    let model = low("model", &low("claude_model", "gemini-helium-medium"));
    let whisper = low("whisper_model", "small");
    let voice = low("voice_provider", "");
    let one_line = |v: &str| re!(r"^[a-z0-9._-]+$").is_match(v);
    let key = match backend.as_str() {
        "agy" if one_line(&model) => Some("AGY_MODEL"),
        "claude_code" if ["haiku", "sonnet", "opus"].contains(&model.as_str()) => Some("CLAUDE_CODE_MODEL"),
        "gemini" if model.starts_with("gemini-") && one_line(&model) => Some("GEMINI_MODEL"),
        "none" => None,
        "agy" | "claude_code" | "gemini" => return err(400, "Modelo de IA no válido"),
        _ => return err(400, "Backend no válido"),
    };
    if !["tiny", "base", "small", "medium", "large-v3-turbo"].contains(&whisper.as_str()) {
        return err(400, "Modelo Whisper no válido");
    }
    let mut up = vec![("LLM_BACKEND", backend.clone()), ("WHISPER_MODEL", whisper.clone())];
    for (k, var) in [
        ("auto_publish", "AUTO_PUBLISH"),
        ("auto_debate_comment", "AUTO_DEBATE_COMMENT"),
        ("block_high_copyright", "BLOCK_HIGH_COPYRIGHT"),
    ] {
        if b.get(k).is_some_and(|v| !v.is_null()) {
            up.push((var, gb(b, k).to_string()));
        }
    }
    // Vacío = las respuestas usan el mismo modelo que los clips
    for (k, var, extra) in [("replies_ai", "IA_RESPUESTAS", ""), ("backup_ai", "IA_RESPALDO", "none")] {
        if b.get(k).is_some_and(Value::is_string) {
            let v = low(k, "");
            if v != extra && !valid_ai(&v) {
                return err(400, "Modelo de IA no válido");
            }
            up.push((var, v));
        }
    }
    match voice.as_str() {
        "none" => up.push(("ENABLE_VOICEOVER", "false".into())),
        "elevenlabs" | "edge" => up.extend([("ENABLE_VOICEOVER", "true".into()), ("VOICE_PROVIDER", voice.clone())]),
        _ => {}
    }
    if let Some(k) = key {
        up.push((k, model.clone()));
    }
    update_env_keys(&up)?;
    let voice = if voice.is_empty() { "elevenlabs".into() } else { voice };
    ok(json!({"ok": true, "models": {"llm_backend": backend, "model": model, "whisper_model": whisper, "voice_provider": voice}}))
}

fn set_pilot(b: &Value) -> Reply {
    let mut up = json!({});
    if let Some(v) = b.get("activo") {
        let on = truthy(Some(v));
        let msg = if on { "Encendido; reviso en unos segundos." } else { "Apagado." };
        up = json!({"activo": on, "no_buscar_antes": "", "fallos_seguidos": 0, "estado": msg});
    }
    for (k, lo, hi) in [("separacion_min", 0, 720), ("max_dia", 1, 50)] {
        if let Some(v) = b.get(k) {
            let Some(n) = num(v) else { return err(400, "Valor no válido") };
            up[k] = json!((n as i64).clamp(lo, hi));
        }
    }
    if let Some(v) = b.get("usar_horas_pico") {
        up["usar_horas_pico"] = json!(truthy(Some(v)));
    }
    if let Some(h) = b.get("horas_pico").and_then(Value::as_array) {
        let set: BTreeSet<u32> = h.iter().filter_map(num).filter(|h| (0.0..24.0).contains(h)).map(|h| h as u32).collect();
        up["horas_pico"] = if set.is_empty() { json!(horario::DEFAULT_HOURS) } else { json!(set) };
    }
    piloto::update(up);
    if let Some(v) = b.get("reparto") {
        publisher::save_reparto(truthy(Some(v)))?;
    }
    if gb(b, "trabajo") {
        piloto::add_job(&b["trabajo"]);
    }
    if gb(b, "activo") || gb(b, "revisar") {
        piloto::wake();
    }
    done(Ok(piloto::summary()))
}

fn part2(b: &Value) -> Reply {
    let Ok(c) = publisher::find_clip(gs(b, "clip_id").trim()) else { return err(404, "Clip no encontrado en la cola.") };
    let mut job = json!({"streamer": gsd(&c, "streamer_name", "Streamer"), "exclude_used": true});
    if let Some(p) = publisher::source_path(&c) {
        publisher::merge(&mut job, &json!({"mode": "file", "file": ps(&p)}));
    } else if gs(&c, "source_url").starts_with("http") {
        publisher::merge(&mut job, &json!({"mode": "url", "url": c["source_url"]}));
    } else {
        return err(404, "No hay video fuente local ni enlace disponible para Parte 2.");
    }
    done(launch(&job).map(|(id, label)| json!({"job_id": id, "label": label})))
}

fn delete_download(id: &str) -> Reply {
    if id.is_empty() || id.contains('/') || id.contains("..") {
        return err(400, "ID de descarga no válido");
    }
    let base = resolve(&downloads());
    let dir = resolve(&base.join(id));
    if dir.parent() != Some(&base) || !dir.is_dir() {
        return err(404, "Descarga no encontrada");
    }
    std::fs::remove_dir_all(dir)?;
    ok(json!({"ok": true, "deleted": id}))
}

fn stop(id: &str) -> Reply {
    if !id.is_empty() {
        if !valid_job(id) {
            return err(400, "Tarea no válida");
        }
        let mut all = jobs();
        let live = all.get_mut(id).and_then(|j| j.exit().is_none().then(|| j.child.id()));
        if let Some(pid) = live {
            terminate(pid);
        } else {
            all.remove(id);
            rm(&job_file(id));
        }
        return ok(json!({"ok": true}));
    }
    piloto::update(json!({"activo": false, "estado": "Apagado al detener todo."}));
    write_atomic(&pause_file(), b"pausa solicitada desde el panel\n")?;
    for j in jobs().values_mut() {
        if j.exit().is_none() {
            terminate(j.child.id());
        }
    }
    ok(json!({"ok": true}))
}

fn api_post(path: &str, b: &Value) -> Option<Reply> {
    let s = Settings::load();
    let get = |k: &str| gs(b, k).trim().to_string();
    Some(match path {
        "/api/streamers/toggle" => streamers("toggle", b),
        "/api/streamers/delete" => streamers("delete", b),
        "/api/streamers/add" => streamers("add", b),
        "/api/clips/efectos" => {
            let id = get("clip_id");
            let mut r = publisher::save_effects(&id, &b["effects"], gb(b, "apply_layout_to_stream"));
            if r.is_ok() && gb(b, "render") {
                r = publisher::reedit(&id, &s);
            }
            done(r.map(|c| json!({"clip": c})))
        }
        "/api/clips/accion" => done(publisher::action(&get("clip_id"), &get("action"), &s).map(|c| json!({"clip": c}))),
        "/api/comunidad/sugerir-respuesta" => {
            let plat = gsd(b, "platform", "facebook");
            done(comunidad::suggest(&get("text"), &get("video_title"), &get("streamer_name"), &plat))
        }
        "/api/comunidad/responder" if get("platform").to_lowercase() != "facebook" => {
            err(400, "En YouTube debes responder directamente en el enlace (copia la respuesta y ábrelo).")
        }
        "/api/comunidad/responder" => done(comunidad::reply_facebook(&get("comment_id"), &get("message"))),
        "/api/comunidad/parte2" => part2(b),
        "/api/piloto" => set_pilot(b),
        "/api/ejecutar" => done(launch(b).map(|(id, label)| json!({"started": true, "job_id": id, "label": label}))),
        "/api/reanudar" => resume(&get("job_id")),
        "/api/parar" => stop(&get("job_id")),
        "/api/modelos" => models(b),
        "/api/descargados/eliminar" => delete_download(&get("id")),
        "/api/campanas/actualizar" => match campanas::refresh() {
            Ok(d) => ok(json!({"ok": true, "total": d["total_publicas"], "elegidas": arr(&d, "campanas").len()})),
            Err(e) => err(502, format!("No se pudo leer Content Rewards: {e}")),
        },
        "/api/campanas/material" => {
            let (id, url) = (get("id"), get("url"));
            if id.is_empty() || !url.starts_with("http") {
                return Some(err(400, "Falta la campaña o el enlace del material"));
            }
            done(campanas::set_material(&id, &url).map(|e| json!({"estado": e})))
        }
        "/api/fuentes" => {
            let f = gsd(b, "fuentes", "directos,videos").trim().to_lowercase();
            if !["directos,videos", "directos", "videos"].contains(&f.as_str()) {
                return Some(err(400, "Fuente no válida"));
            }
            let days = if gb(b, "dias") { b.get("dias").and_then(num).map_or(60, |d| d as i64).clamp(7, 365) } else { 60 };
            let r = update_env_keys(&[("CONTENT_SOURCES", f.clone()), ("VIDEO_MAX_AGE_DAYS", days.to_string())]);
            done(r.map(|_| json!({"fuentes": f, "dias": days})))
        }
        "/api/youtube/reintentar" => {
            let n = if gb(b, "max") { gi(b, "max").clamp(1, 6) } else { 3 };
            done(Ok(publisher::retry_youtube(&s, &Logger::quiet(), n as usize)))
        }
        "/api/youtube/conectar" => done(connect_youtube().map(|_| json!({"started": true}))),
        p => {
            let action = p.strip_prefix("/api/conexiones/")?;
            let red = get("red");
            if !conexiones::REDES.iter().any(|r| r.0 == red) {
                return Some(err(400, "Red no válida"));
            }
            let mut r = connection(action, &red, b)
                .unwrap_or_else(|e| json!({"ok": false, "error": cut(&e.to_string(), 240)}));
            r["redes"] = json!(conexiones::summary());
            ok(r)
        }
    })
}

/// Solo el propio panel puede dar órdenes: otra web abierta en el navegador, no.
/// Quién puede abrir el panel: esta Mac o, si está configurado, la cuenta elegida a través de `tailscale serve`.
/// Tailscale pone la cabecera de identidad y borra la que mande el cliente; con cualquier señal de reenvío se exige todo.
fn allowed(get: &dyn Fn(&str) -> String, post: bool, tail_host: &str, tail_user: &str) -> bool {
    let (host, origin, user) = (get("Host"), get("Origin"), get("Tailscale-User-Login"));
    let relayed = ["X-Forwarded-For", "X-Forwarded-Host", "X-Forwarded-Proto", "Tailscale-Funnel-Request"].iter().any(|h| !get(h).is_empty());
    if user.is_empty() && !relayed {
        return own_origin(&host, if post { &origin } else { "" });
    }
    !tail_host.is_empty()
        && !tail_user.is_empty()
        && get("Tailscale-Funnel-Request").is_empty()
        && host.eq_ignore_ascii_case(tail_host)
        && user.eq_ignore_ascii_case(tail_user)
        && (origin.is_empty() || origin.eq_ignore_ascii_case(&format!("https://{tail_host}")))
}

fn own_origin(host: &str, origin: &str) -> bool {
    let name = host.rsplit_once(':').map_or(host, |h| h.0);
    let from = origin.split_once("://").map_or(origin, |o| o.1);
    ["localhost", "127.0.0.1"].contains(&name) && (origin.is_empty() || from == host)
}

fn read_body(rq: &mut Request) -> Result<Value> {
    let mut raw = String::new();
    rq.as_reader().take(4 << 20).read_to_string(&mut raw)?;
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str::<Value>(&raw).ok().filter(Value::is_object).ok_or_else(|| anyhow!("JSON inválido"))
}

fn handle(mut rq: Request) {
    let url = rq.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let post = *rq.method() == Method::Post;
    if !allowed(&|k| head(&rq, k), post, env("PANEL_TAILSCALE").trim(), env("PANEL_CUENTA").trim()) {
        return send_json(rq, 403, &json!({"ok": false, "error": "Origen no permitido"}));
    }
    if post {
        let b = match read_body(&mut rq) {
            Ok(b) => b,
            Err(_) => return send_json(rq, 400, &json!({"ok": false, "error": "JSON inválido"})),
        };
        return match api_post(path, &b) {
            Some(Ok((code, v))) => send_json(rq, code, &v),
            Some(Err(e)) => send_json(rq, 500, &json!({"ok": false, "error": e.to_string()})),
            None => not_found(rq),
        };
    }
    if *rq.method() != Method::Get {
        return send(rq, 405, "text/plain", vec![], &[]);
    }
    if let Some(rel) = path.strip_prefix("/media/") {
        return serve_file(rq, rel, &output());
    }
    if let Some(rel) = path.strip_prefix("/source/") {
        return serve_file(rq, rel, &downloads());
    }
    match path {
        "/" | "/index.html" => match std::fs::read(ROOT.join("panel.html")) {
            Ok(d) => send(rq, 200, "text/html; charset=utf-8", d, &[]),
            Err(_) => not_found(rq),
        },
        "/favicon.png" | "/favicon.ico" => match std::fs::read(ROOT.join("marca/logo_hoy_tambien.png")) {
            Ok(d) => send(rq, 200, "image/png", d, &[("Cache-Control", "public, max-age=86400")]),
            Err(_) => not_found(rq),
        },
        _ => match api_get(path, query) {
            Some(v) => send_json(rq, 200, &v),
            None => not_found(rq),
        },
    }
}

pub fn serve() -> Result<()> {
    let port = Settings::load().port;
    let srv = Server::http(("127.0.0.1", port)).map_err(|e| anyhow!("{e}")).with_context(|| format!("No se pudo abrir el puerto {port}"))?;
    println!("Hoy También Clips panel en http://localhost:{port}");
    piloto::start();
    let srv = Arc::new(srv);
    for rq in srv.incoming_requests() {
        std::thread::spawn(move || handle(rq));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rangos_de_video() {
        assert_eq!(byte_range("bytes=0-", 100), Some((0, 99)));
        assert_eq!(byte_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(byte_range("bytes=5-7", 100), Some((5, 7)));
        assert_eq!(byte_range("bytes=0-", 20 << 20), Some((0, (8 << 20) - 1)));
        assert_eq!(byte_range("bytes=100-", 100), None);
        assert_eq!(byte_range("bytes=0-", 0), None);
    }

    #[test]
    fn origen() {
        assert!(own_origin("localhost:8770", "") && own_origin("localhost:8770", "http://localhost:8770"));
        assert!(!own_origin("localhost:8770", "https://malo.com") && !own_origin("malo.com:8770", ""));
        assert!(!own_origin("localhost:8770", "null"));
    }

    #[test]
    fn acceso_desde_el_telefono() {
        let (h, u) = ("mac.red.ts.net:8443", "yo@x.com");
        let ok = |hs: &[(&str, &str)], post: bool, th: &str, tu: &str| {
            let get = |k: &str| hs.iter().find(|x| x.0 == k).map(|x| x.1.to_string()).unwrap_or_default();
            allowed(&get, post, th, tu)
        };
        let me = [("Host", h), ("Tailscale-User-Login", u), ("X-Forwarded-For", "100.1.1.1")];
        assert!(ok(&me, false, h, u) && ok(&me, true, h, u));
        assert!(!ok(&me, false, "", "") && !ok(&me, false, h, "") && !ok(&me, false, "otra.red.ts.net", u));
        assert!(!ok(&[("Host", h), ("Tailscale-User-Login", "otro@x.com")], false, h, u));
        assert!(!ok(&[("Host", h)], false, h, u) && !ok(&[("Host", h), ("X-Forwarded-For", "1.1.1.1")], false, h, u));
        // Reenviado que se hace pasar por local, por Funnel o desde otra página
        assert!(!ok(&[("Host", "localhost:8770"), ("X-Forwarded-For", "1.1.1.1")], false, h, u));
        assert!(!ok(&[me[0], me[1], ("Tailscale-Funnel-Request", "?1")], false, h, u));
        assert!(!ok(&[me[0], me[1], ("Origin", "https://malo.com")], true, h, u));
        assert!(ok(&[me[0], me[1], ("Origin", "https://mac.red.ts.net:8443")], true, h, u));
        // Desde la propia Mac todo sigue igual
        assert!(ok(&[("Host", "localhost:8770")], false, h, u) && ok(&[("Host", "127.0.0.1:8770")], true, "", ""));
        assert!(!ok(&[("Host", "malo.com:8770")], false, h, u));
    }

    #[test]
    fn reanuda_tareas_de_python() {
        let old = sv!["/x/.venv/bin/python", "-m", "hoyclips", "--mode", "url", "--url", "https://a"];
        assert_eq!(saved_args(&old), sv!["--mode", "url", "--url", "https://a"]);
        assert_eq!(saved_args(&[]), sv!["--mode", "auto"]);
    }
}
