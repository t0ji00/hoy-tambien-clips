//! YouTube Shorts del canal Hoy También (YouTube Data API v3). Nunca muestra los accesos.
//! El acceso se guarda en credentials/youtube_token.json con el mismo formato que usaba la versión en Python.
use crate::config::*;
use crate::util::*;
use crate::{http, sv};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{Duration, NaiveDateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const SCOPES: [&str; 2] =
    ["https://www.googleapis.com/auth/youtube.upload", "https://www.googleapis.com/auth/youtube.readonly"];

fn token_file() -> PathBuf {
    credentials().join("youtube_token.json")
}
fn channel_file() -> PathBuf {
    credentials().join("youtube_channel.json")
}

fn client_secret() -> Option<PathBuf> {
    [Some(credentials()), ROOT.parent().map(|p| p.join("credentials"))]
        .into_iter()
        .flatten()
        .map(|d| d.join("youtube_client_secret.json"))
        .find(|p| p.is_file())
}

pub fn status() -> Value {
    let info = read_json(&channel_file()).unwrap_or(json!({}));
    json!({
        "connected": token_file().exists(),
        "client_secret_found": client_secret().is_some(),
        "channel_name": gs(&info, "title").trim(),
        "channel_id": gs(&info, "id").trim(),
    })
}

pub fn connected() -> bool {
    token_file().exists()
}

fn expired(expiry: &str) -> bool {
    let clean = expiry.trim_end_matches('Z').split('.').next().unwrap_or("");
    // Se renueva un poco antes, para que no venza a mitad de una subida
    NaiveDateTime::parse_from_str(clean, "%Y-%m-%dT%H:%M:%S").is_ok_and(|e| Utc::now().naive_utc() > e - Duration::seconds(225))
}

fn expiry_from(r: &Value) -> String {
    (Utc::now().naive_utc() + Duration::seconds(gi(r, "expires_in").max(0))).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn token_request(url: &str, params: &[(&str, &str)]) -> Result<Value> {
    if !url.starts_with("https://") {
        bail!("La dirección de Google no es segura.");
    }
    let h = [("Content-Type", "application/x-www-form-urlencoded")];
    let r = http::post(url, &h, http::form(params).as_bytes(), 60)?;
    let j = r.json().unwrap_or_default();
    if !r.ok() || !gb(&j, "access_token") {
        bail!("Google no renovó el acceso ({} {})", gsd(&j, "error", &r.code.to_string()), gs(&j, "error_description"));
    }
    Ok(j)
}

/// Acceso vigente; lo renueva y lo guarda si venció.
fn access() -> Result<String> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut t = read_json(&token_file())
        .context("YouTube no está conectado. Pulsa 'Conectar YouTube' en el panel o ejecuta 'Conectar YouTube.command'.")?;
    if expired(&gs(&t, "expiry")) || !gb(&t, "token") {
        let r = token_request(
            &gsd(&t, "token_uri", "https://oauth2.googleapis.com/token"),
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &gs(&t, "refresh_token")),
                ("client_id", &gs(&t, "client_id")),
                ("client_secret", &gs(&t, "client_secret")),
            ],
        )?;
        t["token"] = r["access_token"].clone();
        t["expiry"] = json!(expiry_from(&r));
        if gb(&r, "refresh_token") {
            t["refresh_token"] = r["refresh_token"].clone();
        }
        write_secret(&token_file(), t.to_string().as_bytes())?;
    }
    Ok(gs(&t, "token"))
}

/// El motivo (uploadLimitExceeded, quotaExceeded...) va en el mensaje: de él depende la pausa de subidas.
fn check(r: http::Resp) -> Result<Value> {
    if r.ok() {
        return r.json();
    }
    let e = r.json().map(|j| j["error"].clone()).unwrap_or_default();
    let why: Vec<String> = arr(&e, "errors").iter().map(|x| gs(x, "reason")).filter(|x| !x.is_empty()).collect();
    bail!("YouTube HTTP {}: {} [{}]", r.code, gsd(&e, "message", "sin detalle"), why.join(", "))
}

/// Consulta de solo lectura a la API.
pub fn api(path: &str, params: &[(&str, &str)]) -> Result<Value> {
    let auth = format!("Bearer {}", access()?);
    let url = format!("https://www.googleapis.com/youtube/v3/{path}?{}", http::form(params));
    check(http::get(&url, &[("Authorization", &auth)], 60)?)
}

fn my_channel() -> Result<Option<Value>> {
    Ok(arr(&api("channels", &[("part", "snippet"), ("mine", "true")])?, "items").first().cloned())
}

/// Comprueba el acceso y devuelve el nombre del canal.
pub fn check_channel() -> Result<String> {
    let c = my_channel()?.context("La cuenta de Google no tiene un canal de YouTube.")?;
    Ok(gs(&c["snippet"], "title"))
}

pub fn disconnect() {
    rm(&token_file());
    rm(&channel_file());
}

fn random_id() -> Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(random::<48>()?))
}

/// Espera la vuelta de Google en esta Mac y devuelve el código de autorización.
fn wait_code(srv: std::net::TcpListener, state: &str) -> Result<String> {
    for conn in srv.incoming() {
        let mut conn = conn?;
        conn.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
        let mut line = String::new();
        if BufReader::new(&conn).read_line(&mut line).is_err() {
            continue;
        }
        let query = line.split_whitespace().nth(1).and_then(|p| p.split_once('?')).map_or("", |p| p.1);
        let get = |k: &str| {
            query.split('&').filter_map(|p| p.split_once('=')).find(|p| p.0 == k).map(|p| http::unquote(&p.1.replace('+', " ")))
        };
        let mine = get("state").as_deref() == Some(state);
        let msg = if mine && get("code").is_some() {
            "Listo. YouTube quedó conectado; ya puedes cerrar esta ventana."
        } else {
            "No se completó la conexión."
        };
        let _ = write!(
            conn,
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
            msg.len()
        );
        if !mine {
            continue; // petición ajena o el icono de la página
        }
        return get("code").ok_or_else(|| anyhow!("Google no dio el permiso: {}", get("error").unwrap_or_default()));
    }
    bail!("Se cerró la espera de Google.")
}

/// Abre el navegador para autorizar el canal y guarda el acceso.
pub fn connect_interactive() -> Result<()> {
    let file = client_secret().context("Falta youtube_client_secret.json en credentials/ (Google Cloud Console → OAuth Desktop app).")?;
    let raw = read_json(&file).context("youtube_client_secret.json no se puede leer.")?;
    let app = raw.get("installed").or(raw.get("web")).context("youtube_client_secret.json no es de una app de escritorio.")?;
    let (id, secret) = (gs(app, "client_id"), gs(app, "client_secret"));
    let token_uri = gsd(app, "token_uri", "https://oauth2.googleapis.com/token");
    let srv = std::net::TcpListener::bind("127.0.0.1:0")?;
    let redirect = format!("http://localhost:{}/", srv.local_addr()?.port());
    let (state, verifier) = (random_id()?, random_id()?);
    let url = format!(
        "{}?{}",
        gsd(app, "auth_uri", "https://accounts.google.com/o/oauth2/auth"),
        http::form(&[
            ("response_type", "code"),
            ("client_id", &id),
            ("redirect_uri", &redirect),
            ("scope", &SCOPES.join(" ")),
            ("state", &state),
            ("code_challenge", &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))),
            ("code_challenge_method", "S256"),
            ("access_type", "offline"),
            ("prompt", "consent"),
        ])
    );
    println!("Autoriza el canal en el navegador. Si no se abre, entra en:\n{url}");
    let _ = run(&mut args("open", &sv![url]), None, 20);
    let code = wait_code(srv, &state)?;
    let r = token_request(
        &token_uri,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect),
            ("client_id", &id),
            ("client_secret", &secret),
            ("code_verifier", &verifier),
        ],
    )?;
    let t = json!({
        "token": r["access_token"], "refresh_token": r["refresh_token"], "token_uri": token_uri,
        "client_id": id, "client_secret": secret, "scopes": SCOPES,
        "universe_domain": "googleapis.com", "account": "", "expiry": expiry_from(&r),
    });
    write_secret(&token_file(), t.to_string().as_bytes())?;
    let ch = my_channel()?.unwrap_or_default();
    let info = json!({"id": gs(&ch, "id"), "title": gsd(&ch["snippet"], "title", "YouTube")});
    write_json(&channel_file(), &info)?;
    println!("✓ Canal de YouTube conectado: {} ({})", gs(&info, "title"), gs(&info, "id"));
    Ok(())
}

fn upload_body(title: &str, desc: &str, hashtags: &[String], privacy: &str) -> Value {
    let mut t = if title.trim().is_empty() { "Clip Hoy También" } else { title.trim() }.to_string();
    if !t.to_lowercase().contains("#shorts") && t.chars().count() <= 92 {
        t += " #Shorts";
    }
    let t = cut(&t, 100);
    let mut tags: Vec<String> =
        hashtags.iter().map(|h| h.trim().trim_start_matches('#').to_string()).filter(|h| !h.is_empty()).take(15).collect();
    if !tags.iter().any(|x| x.to_lowercase() == "shorts") {
        tags.push("shorts".into());
    }
    json!({
        "snippet": {"title": t, "description": cut(if desc.is_empty() { &t } else { desc }, 5000), "tags": tags, "categoryId": "24"},
        "status": {"privacyStatus": privacy, "selfDeclaredMadeForKids": false},
    })
}

pub fn publish(video: &Path, title: &str, desc: &str, hashtags: &[String], privacy: &str, log: &Logger) -> Result<Value> {
    let size = std::fs::metadata(video).with_context(|| format!("No existe el video: {}", video.display()))?.len().to_string();
    let auth = format!("Bearer {}", access()?);
    log.log("publicador", format!("Subiendo a YouTube Shorts (privacidad: {privacy})..."));
    let start = http::post_json(
        "https://www.googleapis.com/upload/youtube/v3/videos?uploadType=resumable&part=snippet%2Cstatus",
        &[("Authorization", &auth), ("X-Upload-Content-Type", "video/mp4"), ("X-Upload-Content-Length", &size)],
        &upload_body(title, desc, hashtags, privacy),
        60,
    )?;
    let to = start.location.clone();
    check(start)?;
    if !to.starts_with("https://") {
        bail!("YouTube no abrió la subida.");
    }
    let h = [("Authorization", auth.as_str()), ("Content-Type", "video/mp4"), ("Content-Length", size.as_str())];
    let r = check(http::put_file(&to, &h, video, 1800)?)?;
    let id = gs(&r, "id");
    if id.is_empty() {
        bail!("YouTube no confirmó el video.");
    }
    Ok(json!({"id": id, "url": format!("https://youtube.com/shorts/{id}"), "privacy": privacy}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vencimiento() {
        assert!(expired("2020-01-01T00:00:00.123456Z"));
        assert!(!expired("2999-01-01T00:00:00Z") && !expired(""));
    }

    #[test]
    fn datos_del_short() {
        let b = upload_body("Hola", "", &sv!["#Clip", " "], "public");
        assert_eq!(b["snippet"]["title"], "Hola #Shorts");
        assert_eq!(b["snippet"]["tags"], json!(["Clip", "shorts"]));
        let long = "x".repeat(120);
        assert_eq!(gs(&upload_body(&long, "", &[], "public")["snippet"], "title").len(), 100);
    }
}
