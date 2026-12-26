//! Configuración, rutas y archivos de estado compartidos.
use crate::util::*;
use anyhow::Result;
use chrono::Local;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, RwLock};

pub const STAGES: [&str; 5] = ["radar", "descarga", "momentos", "editor", "publicador"];

/// Carpeta del proyecto: HT_ROOT, o la primera carpeta con panel.html subiendo desde el programa.
pub static ROOT: LazyLock<PathBuf> = LazyLock::new(|| {
    if let Some(r) = std::env::var_os("HT_ROOT").filter(|r| !r.is_empty()) {
        return resolve(Path::new(&r));
    }
    let exe = std::env::current_exe().map(|e| resolve(&e)).unwrap_or_default();
    let cwd = std::env::current_dir().unwrap_or_default();
    exe.ancestors()
        .skip(1)
        .chain(cwd.ancestors())
        .find(|d| d.join("panel.html").is_file())
        .map_or(cwd.clone(), Path::to_path_buf)
});

macro_rules! dirs { ($($f:ident = $n:expr),*) => { $(pub fn $f() -> PathBuf { ROOT.join($n) })* }; }
dirs!(
    config_dir = "config",
    logs = "logs",
    output = "output",
    downloads = "downloads",
    credentials = "credentials",
    jobs_dir = "logs/jobs",
    pause_file = "logs/PAUSA"
);

pub fn ensure_dirs() {
    for d in [config_dir(), logs(), output(), downloads(), credentials()] {
        let _ = std::fs::create_dir_all(d);
    }
}

// --- Variables (.env) --------------------------------------------------------

static ENV: LazyLock<RwLock<HashMap<String, String>>> = LazyLock::new(Default::default);

/// Valor cambiado desde el panel, del entorno o del .env (en ese orden).
pub fn env(k: &str) -> String {
    if let Some(v) = ENV.read().unwrap().get(k) {
        return v.trim().to_string();
    }
    std::env::var(k).unwrap_or_default().trim().to_string()
}

pub fn env_or(k: &str, d: &str) -> String {
    let v = env(k);
    if v.is_empty() { d.to_string() } else { v }
}

pub fn set_env(k: &str, v: &str) {
    ENV.write().unwrap().insert(k.to_string(), v.to_string());
}

pub fn load_env() {
    let raw = read_lossy(&ROOT.join(".env")).or_else(|| read_lossy(&ROOT.join(".env.example"))).unwrap_or_default();
    let mut map = ENV.write().unwrap();
    for (k, v) in parse_env_text(&raw) {
        if std::env::var_os(&k).is_none() {
            map.entry(k).or_insert(v);
        }
    }
}

pub fn local_env() -> HashMap<String, String> {
    parse_env_text(&read_lossy(&ROOT.join(".env")).unwrap_or_default()).into_iter().collect()
}

/// Cambia claves del .env sin tocar comentarios ni el resto de líneas.
pub fn update_env_keys(updates: &[(&str, String)]) -> Result<()> {
    let path = ROOT.join(".env");
    let raw = read_lossy(&path).or_else(|| read_lossy(&ROOT.join(".env.example"))).unwrap_or_default();
    write_secret(&path, merge_env(&raw, updates).as_bytes())?;
    for (k, v) in updates {
        set_env(k, v);
    }
    Ok(())
}

fn merge_env(raw: &str, updates: &[(&str, String)]) -> String {
    let mut seen = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if !t.is_empty() && !t.starts_with('#') {
            if let Some((k, _)) = line.split_once('=') {
                if let Some((uk, uv)) = updates.iter().find(|(u, _)| *u == k.trim()) {
                    out.push(format!("{uk}={uv}"));
                    seen.push(*uk);
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    for (k, v) in updates {
        if !seen.contains(k) {
            out.push(format!("{k}={v}"));
        }
    }
    out.join("\n") + "\n"
}

pub fn env_bool(k: &str, d: bool) -> bool {
    match env(k).to_lowercase().as_str() {
        "" => d,
        "1" | "true" | "yes" | "si" | "sí" | "on" => true,
        _ => false,
    }
}

/// Activo salvo que diga 0/false/no.
pub fn env_not_off(k: &str) -> bool {
    !matches!(env_or(k, "true").to_lowercase().as_str(), "0" | "false" | "no")
}

/// Editar y transcribir en los núcleos de bajo consumo. NUCLEOS_BAJO_CONSUMO=0 lo apaga.
pub fn low_power() -> bool {
    env_not_off("NUCLEOS_BAJO_CONSUMO")
}

/// Menos trabajo repetido al transcribir y editar. MODO_AHORRO=0 vuelve al modo anterior.
pub fn saving() -> bool {
    env_not_off("MODO_AHORRO")
}

pub fn env_int(k: &str, d: i64) -> i64 {
    env(k).parse().unwrap_or(d)
}

pub fn find_bin(name: &str) -> Option<String> {
    let path = std::env::var("PATH").unwrap_or_default();
    path.split(':')
        .filter(|d| !d.is_empty())
        .chain(["/opt/homebrew/bin", "/usr/local/bin"])
        .map(|d| Path::new(d).join(name))
        .find(|p| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .map(|p| ps(&p))
}

pub fn ffmpeg() -> Result<String> {
    find_bin("ffmpeg").ok_or_else(|| anyhow::anyhow!("No se encontró ffmpeg instalado en el sistema."))
}

// --- Ajustes -----------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Settings {
    pub channel_name: String,
    pub channel_handle: String,
    pub port: u16,
    pub max_streams_per_run: usize,
    pub max_download_minutes: i64,
    pub download_max_height: i64,
    pub clips_per_stream: usize,
    pub clip_min_seconds: i64,
    pub clip_max_seconds: i64,
    pub clip_layout: String,
    pub auto_subtitles: bool,
    pub whisper_model: String,
    pub watermark_text: String,
    pub enable_voiceover: bool,
    pub voice_name: String,
    pub enable_outro_cta: bool,
    pub outro_cta_text: String,
    pub llm_backend: String,
    pub claude_code_model: String,
    pub gemini_model: String,
    pub agy_model: String,
    /// Motor y modelo («motor:modelo») para las respuestas a comentarios; vacío = el mismo de los clips
    pub replies_ai: String,
    /// Motor y modelo que entran si el elegido falla o llega a su límite; «none» = ninguno
    pub backup_ai: String,
    pub publish_platforms: Vec<String>,
    pub publish_dry_run: bool,
    pub require_approval: bool,
    pub auto_publish: bool,
    pub youtube_privacy: String,
}

impl Settings {
    pub fn load() -> Self {
        ensure_dirs();
        load_env();
        let one_of = |k: &str, d: &str, ok: &[&str]| {
            let v = env_or(k, d).to_lowercase();
            if ok.contains(&v.as_str()) { v } else { d.to_string() }
        };
        // Una lista vacía en el .env significa "ninguna red"; solo si falta la clave se usa la de siempre
        let plats = if ENV.read().unwrap().contains_key("PUBLISH_PLATFORMS") || std::env::var("PUBLISH_PLATFORMS").is_ok() {
            env("PUBLISH_PLATFORMS")
        } else {
            "facebook,youtube".into()
        };
        Settings {
            channel_name: env_or("CHANNEL_NAME", "Hoy También"),
            channel_handle: env_or("CHANNEL_HANDLE", "@mi_canal"),
            port: env_int("HT_PORT", 8770) as u16,
            max_streams_per_run: env_int("MAX_STREAMS_PER_RUN", 2).max(0) as usize,
            max_download_minutes: env_int("STREAM_MAX_DOWNLOAD_MINUTES", 45),
            download_max_height: env_int("DOWNLOAD_MAX_HEIGHT", 720),
            clips_per_stream: env_int("CLIPS_PER_STREAM", 5).max(0) as usize,
            clip_min_seconds: env_int("CLIP_MIN_SECONDS", 20),
            clip_max_seconds: env_int("CLIP_MAX_SECONDS", 55),
            clip_layout: one_of("CLIP_LAYOUT", "blur", &["blur", "crop"]),
            auto_subtitles: env_bool("AUTO_SUBTITLES", true),
            whisper_model: env_or("WHISPER_MODEL", "small"),
            watermark_text: env_or("WATERMARK_TEXT", "Hoy También"),
            enable_voiceover: env_bool("ENABLE_VOICEOVER", true),
            voice_name: env_or("VOICE_NAME", "es-DO-EmilioNeural"),
            enable_outro_cta: env_bool("ENABLE_OUTRO_CTA", true),
            outro_cta_text: env_or("OUTRO_CTA_TEXT", "Si te gustó, dale me gusta y síguenos en Hoy También."),
            llm_backend: env_or("LLM_BACKEND", "agy").to_lowercase(),
            claude_code_model: env_or("CLAUDE_CODE_MODEL", "sonnet"),
            gemini_model: env_or("GEMINI_MODEL", "gemini-2.5-flash"),
            agy_model: env_or("AGY_MODEL", "gemini-helium-medium"),
            replies_ai: env("IA_RESPUESTAS"),
            backup_ai: env_or("IA_RESPALDO", "claude_code:sonnet"),
            publish_platforms: plats.split(',').map(|p| p.trim().to_lowercase()).filter(|p| !p.is_empty()).collect(),
            publish_dry_run: env_bool("PUBLISH_DRY_RUN", true),
            require_approval: env_bool("REQUIRE_APPROVAL", true),
            auto_publish: env_bool("AUTO_PUBLISH", false),
            youtube_privacy: one_of("YOUTUBE_PRIVACY", "public", &["public", "unlisted", "private"]),
        }
    }
}

// --- Progreso ------------------------------------------------------------------

#[derive(Default)]
pub struct Prog<'a> {
    pub active: bool,
    pub stage: &'a str,
    pub percent: Option<f64>,
    pub detail: &'a str,
    pub speed: &'a str,
    pub eta: &'a str,
    pub streamer: &'a str,
    pub reset: bool,
}

pub fn zero_stages() -> Value {
    json!({"radar": 0.0, "descarga": 0.0, "momentos": 0.0, "editor": 0.0, "publicador": 0.0})
}

fn progress_file() -> PathBuf {
    logs().join("progreso.json")
}

pub fn write_progress(p: Prog) {
    let job = env("HT_JOB_ID");
    let target = if job.is_empty() { progress_file() } else { jobs_dir().join(format!("{job}.json")) };
    let prev = if p.reset { Value::Null } else { read_json(&target).unwrap_or(Value::Null) };
    let mut stages = prev.get("stage_percents").filter(|s| truthy(Some(s))).cloned().unwrap_or_else(zero_stages);
    if let (Some(pc), Some(slot)) = (p.percent, stages.get_mut(p.stage)) {
        *slot = json!(round(pc.clamp(0.0, 100.0), 1));
    }
    let mut payload = json!({
        "job_id": job, "active": p.active, "stage": p.stage, "percent": p.percent.map(|x| round(x, 1)),
        "detail": p.detail, "speed": p.speed, "eta": p.eta, "streamer": p.streamer,
        "stage_percents": stages, "updated_at": now_iso(),
    });
    // Conserva cómo se lanzó la tarea, para poder reanudarla
    for k in ["cmd", "label", "mode"] {
        if let Some(v) = read_json(&target).and_then(|v| v.get(k).cloned()) {
            payload[k] = v;
        }
    }
    let data = payload.to_string();
    let _ = write_atomic(&target, data.as_bytes());
    if target != progress_file() {
        let _ = write_atomic(&progress_file(), data.as_bytes());
    }
}

pub fn read_progress() -> Value {
    let mut d = read_json(&progress_file()).filter(|d| d.is_object() && truthy(Some(d))).unwrap_or_else(|| {
        json!({"job_id": "", "active": false, "stage": "", "percent": null, "detail": "", "speed": "", "eta": "", "streamer": ""})
    });
    if d.get("stage_percents").is_none() {
        d["stage_percents"] = zero_stages();
    }
    d
}

// --- Datos -----------------------------------------------------------------------

pub fn load_streamers() -> Vec<Value> {
    read_json(&config_dir().join("streamers.json")).map(|d| arr(&d, "streamers").to_vec()).unwrap_or_default()
}

pub fn save_streamers(s: &[Value]) -> Result<()> {
    write_json(&config_dir().join("streamers.json"), &json!({"streamers": s}))
}

pub fn load_processed() -> Map<String, Value> {
    match read_json(&logs().join("procesados.json")) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

pub fn save_processed(m: Map<String, Value>) -> Result<()> {
    write_json(&logs().join("procesados.json"), &Value::Object(m))
}

fn queue_file() -> PathBuf {
    logs().join("cola.json")
}

pub fn load_queue() -> Vec<Value> {
    // El panel en Python escribe el archivo de una vez: si justo está a medias, espera un momento
    for _ in 0..10 {
        match read_json(&queue_file()) {
            Some(Value::Array(a)) => return a,
            Some(d) => return arr(&d, "clips").to_vec(),
            None if !queue_file().exists() => return vec![],
            None => std::thread::sleep(std::time::Duration::from_millis(60)),
        }
    }
    vec![]
}

pub fn save_queue(q: &[Value]) -> Result<()> {
    // Una cola ilegible nunca se pisa con una casi vacía
    if read_json(&queue_file()).is_none() && std::fs::metadata(queue_file()).is_ok_and(|m| m.len() > 2) {
        let _ = std::fs::copy(queue_file(), logs().join(format!("cola-danada-{}.json", Local::now().format("%Y%m%d%H%M%S"))));
    }
    write_json(&queue_file(), &Value::Array(q.to_vec()))
}

/// Cambios a la cola de uno en uno, también entre el panel y una tarea que esté corriendo.
pub struct QueueGuard {
    _here: std::sync::MutexGuard<'static, ()>,
    _file: Option<std::fs::File>,
}

pub fn lock_queue() -> QueueGuard {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let here = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let file = std::fs::File::create(logs().join(".cola.lock")).ok().filter(|f| f.lock().is_ok());
    QueueGuard { _here: here, _file: file }
}

/// Relee la cola, aplica el cambio al clip y la guarda.
pub fn edit_clip(clip_id: &str, f: impl FnOnce(&mut Value)) -> Result<Option<Value>> {
    let _g = lock_queue();
    let mut q = load_queue();
    let Some(c) = q.iter_mut().find(|c| gs(c, "clip_id") == clip_id) else { return Ok(None) };
    f(c);
    let out = c.clone();
    save_queue(&q)?;
    Ok(Some(out))
}

// --- Registro ----------------------------------------------------------------------

pub struct Logger {
    path: Option<PathBuf>,
}

impl Logger {
    pub fn new(path: PathBuf) -> Self {
        Logger { path: Some(path) }
    }
    pub fn quiet() -> Self {
        Logger { path: None }
    }
    pub fn log(&self, who: &str, msg: impl AsRef<str>) {
        let Some(path) = &self.path else { return };
        let line = format!("{} {who:<12} {}", Local::now().format("%H:%M:%S"), msg.as_ref());
        println!("{line}");
        if let Some(p) = path.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_conserva_comentarios() {
        let raw = "# nota\nA=1\n\nB = 2\n";
        assert_eq!(merge_env(raw, &[("B", "9".into()), ("C", "x".into())]), "# nota\nA=1\n\nB=9\nC=x\n");
    }
}
