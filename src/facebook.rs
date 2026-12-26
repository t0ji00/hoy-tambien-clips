//! Facebook Reels de la página Hoy También (Meta Graph). Nunca muestra los accesos.
//! Solo lee META_PAGE_ID y META_PAGE_ACCESS_TOKEN del .env de este proyecto.
use crate::config::*;
use crate::util::*;
use crate::{clipper, http, sv};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::Path;
use std::time::Duration;

const VERSION: &str = "v27.0";

/// Página y acceso, si están los dos.
pub fn credentials() -> Option<(String, String)> {
    let e = local_env();
    let get = |k: &str| e.get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    Some((get("META_PAGE_ID")?, get("META_PAGE_ACCESS_TOKEN")?))
}

pub fn status() -> Value {
    let ok = credentials().is_some();
    json!({"connected": ok, "source": if ok { "local" } else { "missing" }, "page_id_set": ok, "token_set": ok})
}

fn check(r: http::Resp) -> Result<Value> {
    if r.ok() {
        return r.json();
    }
    let msg = r.json().ok().map(|j| gs(&j["error"], "message")).filter(|m| !m.is_empty()).unwrap_or_else(|| r.text());
    bail!("Meta HTTP {}: {}", r.code, cut(&msg, 400))
}

fn with_token(params: &[(&str, &str)], token: &str) -> String {
    let mut p = params.to_vec();
    p.push(("access_token", token));
    http::form(&p)
}

pub fn get(path: &str, token: &str, params: &[(&str, &str)]) -> Result<Value> {
    check(http::get(&format!("https://graph.facebook.com/{VERSION}/{path}?{}", with_token(params, token)), &[], 20)?)
}

pub fn post(path: &str, token: &str, params: &[(&str, &str)]) -> Result<Value> {
    let body = with_token(params, token);
    let h = [("Content-Type", "application/x-www-form-urlencoded")];
    check(http::post(&format!("https://graph.facebook.com/{VERSION}/{path}"), &h, body.as_bytes(), 300)?)
}

type Part<'a> = (&'a str, String, &'a str, Vec<u8>);

fn post_files(url: &str, fields: &[(&str, &str)], files: &[Part], secs: u64) -> Result<Value> {
    let (ctype, body) = http::multipart(fields, files);
    check(http::post(url, &[("Content-Type", &ctype)], &body, secs)?)
}

fn cover_part<'a>(field: &'a str, cover: Option<&Path>) -> Option<Part<'a>> {
    let c = cover?;
    let ctype = if ["jpg", "jpeg"].contains(&ext(c).as_str()) { "image/jpeg" } else { "image/png" };
    Some((field, fname(c), ctype, std::fs::read(c).ok()?))
}

/// Sube el video con curl; el acceso va por la entrada estándar para que no se vea en la lista de procesos.
fn upload(url: &str, token: &str, video: &Path) -> Result<()> {
    let size = std::fs::metadata(video)?.len();
    let cfg = format!("header = \"Authorization: OAuth {token}\"\nheader = \"offset: 0\"\nheader = \"file_size: {size}\"\n");
    let a = sv!["-s", "-K", "-", "-X", "POST", url, "--data-binary", format!("@{}", ps(video))];
    let o = run(&mut args("curl", &a), Some(&cfg), 1200)?;
    let r: Value = serde_json::from_slice(&o.stdout).unwrap_or_default();
    if !gb(&r, "success") && !gb(&r, "id") {
        let msg = if o.stdout.is_empty() { o.stderr } else { String::from_utf8_lossy(&o.stdout).into_owned() };
        bail!("Subida rechazada por Meta: {}", cut(&msg, 300));
    }
    Ok(())
}

/// Publica el clip como Reel (o como video normal si pasa de 90 s).
pub fn publish(video: &Path, cover: Option<&Path>, desc: &str, log: &Logger) -> Result<Value> {
    if !video.is_file() {
        bail!("No existe el video: {}", video.display());
    }
    let (page, token) =
        credentials().context("No hay credenciales de Facebook configuradas (META_PAGE_ID / META_PAGE_ACCESS_TOKEN).")?;
    log.log("publicador", "Subiendo a Facebook Reels...");
    if clipper::probe_duration(video) > 90.0 {
        let mut files = vec![("source", fname(video), "video/mp4", std::fs::read(video)?)];
        files.extend(cover_part("thumb", cover));
        let r = post_files(
            &format!("https://graph-video.facebook.com/{VERSION}/{page}/videos"),
            &[("description", desc), ("published", "true"), ("access_token", &token)],
            &files,
            1200,
        )?;
        let id = gs(&r, "id");
        if id.is_empty() {
            bail!("Facebook no confirmó el video.");
        }
        return Ok(json!({"id": id, "url": format!("https://www.facebook.com/{id}"), "source": "local"}));
    }

    let reels = format!("{page}/video_reels");
    let init = post(&reels, &token, &[("upload_phase", "start")])?;
    let id = gs(&init, "video_id");
    if id.is_empty() {
        bail!("Facebook no abrió la subida.");
    }
    upload(&gsd(&init, "upload_url", &format!("https://rupload.facebook.com/video-upload/{VERSION}/{id}")), &token, video)?;
    if let Some(p) = cover_part("source", cover) {
        // Sin portada propia el reel sale igual
        let url = format!("https://graph.facebook.com/{VERSION}/{id}/thumbnails");
        let _ = post_files(&url, &[("is_preferred", "true"), ("access_token", &token)], &[p], 300);
    }
    post(&reels, &token, &[("upload_phase", "finish"), ("video_id", &id), ("video_state", "PUBLISHED"), ("description", desc)])?;

    let mut link = format!("https://www.facebook.com/reel/{id}");
    for _ in 0..30 {
        std::thread::sleep(Duration::from_secs(6));
        // El reel ya se envió: un fallo al consultar no debe hacer que se suba otra vez
        let Ok(st) = get(&id, &token, &[("fields", "status,permalink_url")]) else { continue };
        let l = gs(&st, "permalink_url");
        if !l.is_empty() {
            link = if l.starts_with('/') { format!("https://www.facebook.com{l}") } else { l };
        }
        match gs(&st["status"], "video_status").as_str() {
            "ready" | "published" => break,
            "error" => bail!("Facebook rechazó el reel: {}", st["status"]),
            _ => {}
        }
    }
    Ok(json!({"id": id, "url": link, "source": "local"}))
}
