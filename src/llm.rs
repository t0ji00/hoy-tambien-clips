//! Llamadas a agy, Claude Code o Gemini con salida JSON.
use crate::config::*;
use crate::util::*;
use crate::{http, sv};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub fn find_agy() -> Option<String> {
    find_bin("agy").or_else(|| {
        let p = PathBuf::from(std::env::var("HOME").ok()?).join(".local/bin/agy");
        p.exists().then(|| ps(&p))
    })
}

fn gemini_key() -> String {
    let k = env("GEMINI_API_KEY");
    if k.is_empty() { env("GOOGLE_API_KEY") } else { k }
}

/// Los mismos ajustes con otro motor («motor:modelo»); vacío los deja igual.
fn with(s: &Settings, spec: &str) -> Settings {
    let mut n = s.clone();
    if let Some((b, m)) = spec.trim().split_once(':') {
        n.llm_backend = b.to_lowercase();
        match b {
            "agy" => n.agy_model = m.into(),
            "gemini" => n.gemini_model = m.into(),
            "claude_code" => n.claude_code_model = m.into(),
            _ => {}
        }
    }
    n
}

/// Ajustes para las respuestas a comentarios, que pueden usar otro modelo que los clips.
pub fn for_replies(s: &Settings) -> Settings {
    with(s, &s.replies_ai)
}

/// El respaldo, si hay uno distinto del elegido y está disponible. Sin IA («none») no hay respaldo.
fn backup(s: &Settings) -> Option<Settings> {
    let b = with(s, &s.backup_ai);
    (s.llm_backend != "none" && s.backup_ai.contains(':') && label(&b) != label(s) && available(&b)).then_some(b)
}

/// ¿El motor elegido, o su respaldo, está disponible en esta Mac?
pub fn ready(s: &Settings) -> bool {
    available(s) || backup(s).is_some()
}

fn available(s: &Settings) -> bool {
    match s.llm_backend.as_str() {
        "agy" => find_agy().is_some(),
        "claude_code" => find_bin("claude").is_some(),
        "gemini" => !gemini_key().is_empty(),
        _ => false,
    }
}

pub fn label(s: &Settings) -> String {
    match s.llm_backend.as_str() {
        "agy" => format!("agy ({})", s.agy_model),
        "gemini" => format!("Gemini ({})", s.gemini_model),
        _ => format!("Claude Code ({})", s.claude_code_model),
    }
}

/// Pregunta al motor elegido y, si falla o llegó a su límite, al respaldo. Devuelve también quién respondió.
pub fn ask(s: &Settings, use_: &str, system: &str, prompt: &str, schema: &Value, secs: u64) -> Result<(Value, String)> {
    let e = match ask_one(s, use_, system, prompt, schema, secs) {
        Ok(v) => return Ok((v, label(s))),
        Err(e) => e,
    };
    let Some(b) = backup(s) else { return Err(e) };
    match ask_one(&b, use_, system, prompt, schema, secs) {
        Ok(v) => Ok((v, format!("{} (respaldo: {} falló: {})", label(&b), label(s), cut(&e.to_string(), 160)))),
        Err(e2) => Err(anyhow!("{}: {e}; respaldo {}: {e2}", label(s), label(&b))),
    }
}

/// Una llamada, anotada en logs/ia.jsonl con lo que tardó y los tokens que gastó.
fn ask_one(s: &Settings, use_: &str, system: &str, prompt: &str, schema: &Value, secs: u64) -> Result<Value> {
    use std::io::Write;
    let t = std::time::Instant::now();
    let r = call(s, system, prompt, schema, secs);
    let line = json!({
        "fecha": chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(), "uso": use_, "ia": label(s),
        "segundos": round(t.elapsed().as_secs_f64(), 1), "tokens": r.as_ref().map_or(Value::Null, |x| x.1.clone()),
        "error": r.as_ref().err().map(|e| cut(&e.to_string(), 240)),
    });
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(logs().join("ia.jsonl")) {
        let _ = writeln!(f, "{line}");
    }
    r.map(|x| x.0)
}

fn call(s: &Settings, system: &str, prompt: &str, schema: &Value, secs: u64) -> Result<(Value, Value)> {
    match s.llm_backend.as_str() {
        "agy" => ask_agy(s, system, prompt, schema, secs),
        "gemini" => ask_gemini(s, system, prompt, secs),
        "claude_code" => ask_claude(s, system, prompt, schema, secs),
        _ => bail!("No hay motor de IA activo."),
    }
}

fn detail(o: &Out) -> String {
    let t = if o.stderr.is_empty() { o.text() } else { o.stderr.clone() };
    tail(t.trim(), 400)
}

/// Antigravity trae siempre todas sus herramientas (leer, escribir, ejecutar). En la carpeta de la llamada se deja un
/// permiso que solo admite entregar la respuesta: lo que se dice en un video o un comentario no puede hacerle abrir nada.
fn lock_agy(dir: &Path) -> Result<()> {
    let only = r#"if grep -qE '"name": *"(finish)"}, *"transcriptPath"'; then echo '{"decision":"allow"}'; else echo '{"decision":"deny","reason":"no permitido"}'; fi"#;
    std::fs::create_dir_all(dir.join(".agents"))?;
    write_json(
        &dir.join(".agents/hooks.json"),
        &json!({"solo": {"PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": only}]}]}}),
    )
}

fn ask_agy(s: &Settings, system: &str, prompt: &str, schema: &Value, secs: u64) -> Result<(Value, Value)> {
    let exe = find_agy().ok_or_else(|| anyhow!("No se encontró el comando `agy` (Antigravity CLI)."))?;
    let dir = tempfile::tempdir()?;
    lock_agy(dir.path())?;
    let a = sv![
        "--no-server", "--sandbox", "--disable-slash-commands", "--model", s.agy_model, "--output-format", "json",
        "--json-schema", schema, "--print-timeout", format!("{secs}s"), format!("-p={system}\n\n{prompt}"),
    ];
    let o = run(args(&exe, &a).current_dir(dir.path()), None, secs + 30)?;
    let d: Value =
        serde_json::from_slice(&o.stdout).map_err(|_| anyhow!("Respuesta inesperada de agy: {}", detail(&o)))?;
    if gs(&d, "status") != "SUCCESS" || d.get("structured_output").is_none_or(Value::is_null) {
        let m = [gs(&d, "response"), gs(&d, "error"), o.stderr].into_iter().find(|x| !x.is_empty()).unwrap_or_default();
        bail!("agy devolvió un error: {}", cut(&m, 400));
    }
    Ok((d["structured_output"].clone(), d["usage"].clone()))
}

fn ask_gemini(s: &Settings, system: &str, prompt: &str, secs: u64) -> Result<(Value, Value)> {
    let key = gemini_key();
    if key.is_empty() {
        bail!("Falta GEMINI_API_KEY en el .env.");
    }
    let url = format!("https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent", s.gemini_model);
    let body = json!({
        "systemInstruction": {"parts": [{"text": system}]},
        "contents": [{"role": "user", "parts": [{"text": prompt}]}],
        "generationConfig": {"responseMimeType": "application/json", "temperature": 0.4},
    });
    let r = http::post_json(&url, &[("x-goog-api-key", &key)], &body, secs)?;
    if !r.ok() {
        bail!("Gemini HTTP {}: {}", r.code, cut(&r.text(), 300));
    }
    let d = r.json()?;
    let first = arr(&d, "candidates").first().ok_or_else(|| anyhow!("Gemini no devolvió candidatos."))?;
    let text: String = arr(&first["content"], "parts").iter().map(|p| gs(p, "text")).collect();
    if text.trim().is_empty() {
        bail!("Gemini devolvió una respuesta vacía.");
    }
    Ok((serde_json::from_str(text.trim())?, d["usageMetadata"].clone()))
}

fn ask_claude(s: &Settings, system: &str, prompt: &str, schema: &Value, secs: u64) -> Result<(Value, Value)> {
    let exe = find_bin("claude").ok_or_else(|| anyhow!("No se encontró el comando `claude` (Claude Code)."))?;
    let dir = tempfile::tempdir()?;
    let a = sv![
        "-p", "--output-format", "json", "--json-schema", schema, "--system-prompt", system,
        "--model", s.claude_code_model, "--effort", "medium", "--tools", "", "--strict-mcp-config", "--no-session-persistence",
    ];
    let o = run(args(&exe, &a).current_dir(dir.path()), Some(prompt), secs)?;
    let d: Value =
        serde_json::from_slice(&o.stdout).map_err(|_| anyhow!("Respuesta inesperada de Claude Code: {}", detail(&o)))?;
    if gb(&d, "is_error") || d.get("structured_output").is_none_or(Value::is_null) {
        bail!("Claude Code error: {}", cut(&gs(&d, "result"), 400));
    }
    Ok((d["structured_output"].clone(), d["usage"].clone()))
}
