//! Llamadas a agy, Claude Code o Gemini con salida JSON.
use crate::config::*;
use crate::util::*;
use crate::{http, sv};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::path::PathBuf;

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

/// ¿El motor elegido en los ajustes está disponible en esta Mac?
pub fn ready(s: &Settings) -> bool {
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

pub fn ask(s: &Settings, system: &str, prompt: &str, schema: &Value, secs: u64) -> Result<Value> {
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

fn ask_agy(s: &Settings, system: &str, prompt: &str, schema: &Value, secs: u64) -> Result<Value> {
    let exe = find_agy().ok_or_else(|| anyhow!("No se encontró el comando `agy` (Antigravity CLI)."))?;
    let dir = tempfile::tempdir()?;
    let a = sv![
        "--no-server", "--disable-slash-commands", "--model", s.agy_model, "--output-format", "json",
        "--json-schema", schema, "--print-timeout", format!("{secs}s"), format!("-p={system}\n\n{prompt}"),
    ];
    let o = run(args(&exe, &a).current_dir(dir.path()), None, secs + 30)?;
    let d: Value =
        serde_json::from_slice(&o.stdout).map_err(|_| anyhow!("Respuesta inesperada de agy: {}", detail(&o)))?;
    if gs(&d, "status") != "SUCCESS" || d.get("structured_output").is_none_or(Value::is_null) {
        let m = [gs(&d, "response"), gs(&d, "error"), o.stderr].into_iter().find(|x| !x.is_empty()).unwrap_or_default();
        bail!("agy devolvió un error: {}", cut(&m, 400));
    }
    Ok(d["structured_output"].clone())
}

fn ask_gemini(s: &Settings, system: &str, prompt: &str, secs: u64) -> Result<Value> {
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
    Ok(serde_json::from_str(text.trim())?)
}

fn ask_claude(s: &Settings, system: &str, prompt: &str, schema: &Value, secs: u64) -> Result<Value> {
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
    Ok(d["structured_output"].clone())
}
