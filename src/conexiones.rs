//! Conexiones: estado y comprobación de cada red donde se publican los clips.
use crate::config::*;
use crate::util::*;
use crate::{facebook, publisher, tiktok, youtube};
use anyhow::{Context, Result};
use chrono::{Duration, Local};
use serde_json::{Value, json};
use std::path::PathBuf;

pub const REDES: [(&str, &str); 3] = [("facebook", "Facebook"), ("youtube", "YouTube"), ("tiktok", "TikTok")];

fn file() -> PathBuf {
    logs().join("conexiones.json")
}

fn save(red: &str, fields: Value) {
    let mut d = read_json(&file()).filter(Value::is_object).unwrap_or(json!({}));
    if !d[red].is_object() {
        d[red] = json!({});
    }
    publisher::merge(&mut d[red], &fields);
    let _ = write_json(&file(), &d);
}

pub fn connected(red: &str) -> bool {
    match red {
        "facebook" => facebook::credentials().is_some(),
        "youtube" => youtube::connected(),
        _ => tiktok::connected(),
    }
}

fn ask(red: &str) -> Result<String> {
    match red {
        "facebook" => {
            let (page, token) = facebook::credentials().context("Facebook no está conectado.")?;
            Ok(gs(&facebook::get(&page, &token, &[("fields", "name")])?, "name"))
        }
        "youtube" => youtube::check_channel(),
        _ => tiktok::check(),
    }
}

/// Pregunta a la red si el acceso sigue funcionando y guarda el resultado.
pub fn check(red: &str) -> Value {
    if !connected(red) {
        save(red, json!({"error": "", "cuenta": "", "comprobado": ""}));
        let name = REDES.iter().find(|r| r.0 == red).map_or(red, |r| r.1);
        return json!({"ok": false, "error": format!("{name} no está conectado.")});
    }
    match ask(red) {
        Ok(cuenta) => {
            save(red, json!({"error": "", "cuenta": cuenta, "comprobado": now_iso()}));
            json!({"ok": true, "cuenta": cuenta})
        }
        Err(e) => {
            let msg = cut(&e.to_string(), 220);
            save(red, json!({"error": msg, "comprobado": now_iso()}));
            json!({"ok": false, "error": msg})
        }
    }
}

pub fn summary() -> Vec<Value> {
    let saved = read_json(&file()).unwrap_or(json!({}));
    let queue = load_queue();
    let platforms = Settings::load().publish_platforms;
    let day = iso(Local::now() - Duration::hours(24));
    let mut out = vec![];
    for (red, name) in REDES {
        let info = saved.get(red).cloned().unwrap_or(json!({}));
        let mut logs: Vec<(String, &Value, &Value)> = queue
            .iter()
            .flat_map(|c| arr(c, "publish_log").iter().map(move |l| (gs(l, "at"), l, c)))
            .filter(|x| gs(x.1, "platform") == red)
            .collect();
        logs.sort_by(|a, b| b.0.cmp(&a.0));
        let last = logs.iter().find(|x| gb(x.1, "ok") && gs(x.1, "mode") == "live");
        let on = connected(red);
        let mut account = gs(&info, "cuenta");
        if account.is_empty() {
            account = match red {
                "youtube" => gs(&youtube::status(), "channel_name"),
                "tiktok" => tiktok::account_name(),
                _ => String::new(),
            };
        }
        let mut notice = gs(&info, "error");
        if let Some(b) = publisher::youtube_blocked().filter(|_| red == "youtube") {
            notice = format!("YouTube puso un límite de subidas; se reintenta después de las {}.", b.format("%I:%M %p del %d/%m"));
        } else if let Some(f) = logs.first().filter(|f| notice.is_empty() && !gb(f.1, "ok")) {
            notice = format!("La última subida falló: {}", cut(&gsd(f.1, "error", "sin detalle"), 180));
        }
        let active = if red == "tiktok" { tiktok::active() } else { on && platforms.iter().any(|p| p == red) };
        out.push(json!({
            "id": red, "nombre": name, "conectado": on, "activo": active,
            "cuenta": if on { account } else { String::new() }, "aviso": if on { notice } else { String::new() },
            "comprobado": gs(&info, "comprobado"),
            "hoy": logs.iter().filter(|x| gb(x.1, "ok") && x.0 > day).count(),
            "max": if red == "tiktok" { tiktok::MAX_DIA } else { 0 },
            "ultima": last.map(|x| json!({"at": x.0, "titulo": gs(x.2, "title"), "url": gs(x.1, "url")})),
        }));
    }
    out
}
