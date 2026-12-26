//! TikTok a través de Buffer. La clave vive solo en credentials/buffer.json y nunca se muestra.
use crate::config::*;
use crate::util::*;
use crate::{http, publisher, re};
use anyhow::{Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::Local;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const API: &str = "https://api.buffer.com";
pub const MAX_DIA: usize = 15; // tope diario de TikTok
const MAX_TEXTO: usize = 2200;
const MAX_HASHTAGS: usize = 5;

/// Fallo que no es culpa del clip (clave, conexión, límite): el clip queda pendiente.
#[derive(Debug)]
pub struct AccountError(String);

impl std::fmt::Display for AccountError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for AccountError {}

fn account(msg: impl Into<String>) -> anyhow::Error {
    AccountError(msg.into()).into()
}

pub fn is_account(e: &anyhow::Error) -> bool {
    e.is::<AccountError>()
}

fn cred_file() -> PathBuf {
    credentials().join("buffer.json")
}
fn cred() -> Value {
    read_json(&cred_file()).filter(Value::is_object).unwrap_or(json!({}))
}
fn save(v: &Value) -> Result<()> {
    write_secret(&cred_file(), v.to_string().as_bytes())
}

fn send(url: &str, body: &[u8], headers: &[(&str, &str)], key: &str, secs: u64) -> Result<Value> {
    let auth = format!("Bearer {key}");
    let mut h = vec![("Authorization", auth.as_str()), ("User-Agent", "HoyTambienClips/1.0")];
    h.extend_from_slice(headers);
    let r = http::post(url, &h, body, secs).map_err(|e| account(format!("Sin conexión con Buffer: {e}")))?;
    match r.code {
        200..=299 => r.json(),
        401 => Err(account("Buffer no aceptó la clave. Crea otra y vuelve a pegarla.")),
        403 => Err(account("A la clave de Buffer le faltan permisos (necesita publicar y subir archivos).")),
        429 => Err(account("Buffer pidió esperar: se llegó al límite de solicitudes.")),
        c => {
            let detail = r.json().ok().and_then(|j| arr(&j, "errors").first().map(|e| cut(&gs(e, "message"), 160))).unwrap_or_default();
            let msg = format!("Buffer respondió {c}. {detail}").trim().to_string();
            Err(if c >= 500 { account(msg) } else { anyhow!(msg) })
        }
    }
}

fn gql(query: &str, vars: Value, key: &str) -> Result<Value> {
    let body = json!({"query": query, "variables": vars}).to_string();
    let out = send(API, body.as_bytes(), &[("Content-Type", "application/json")], key, 60)?;
    if let Some(e) = arr(&out, "errors").first() {
        bail!("Buffer: {}", cut(&gsd(e, "message", "error"), 200));
    }
    Ok(out.get("data").cloned().unwrap_or_default())
}

// --- Conexión -----------------------------------------------------------------

const Q_CHANNELS: &str = "query($id: OrganizationId!) { channels(input: { organizationId: $id }) { id name service } }";

/// Comprueba la clave, busca la cuenta de TikTok y guarda todo en la Mac.
pub fn connect(key: &str) -> Result<Value> {
    let key = key.trim();
    if key.is_empty() {
        bail!("Falta la clave de Buffer.");
    }
    let acc = gql("query { account { organizations { id name } } }", json!({}), key)?;
    let mut found = vec![];
    for org in arr(&acc["account"], "organizations") {
        let d = gql(Q_CHANNELS, json!({"id": org["id"]}), key)?;
        for c in arr(&d, "channels").iter().filter(|c| gs(c, "service").to_lowercase() == "tiktok") {
            found.push((gs(org, "id"), gs(c, "id"), gs(c, "name")));
        }
    }
    if found.is_empty() {
        bail!("La clave funciona, pero en Buffer no hay ninguna cuenta de TikTok conectada.");
    }
    // Con varias cuentas de TikTok se usa la que coincide con CHANNEL_HANDLE
    let plain = |n: &str| n.to_lowercase().chars().filter(char::is_ascii_alphanumeric).collect::<String>();
    let own = plain(&env("CHANNEL_HANDLE"));
    let hit = found.iter().find(|c| !own.is_empty() && plain(&c.2).contains(&own));
    let Some((org, channel, name)) = hit.or(if found.len() == 1 { found.first() } else { None }) else {
        let names: Vec<&str> = found.iter().map(|c| c.2.as_str()).collect();
        bail!("Buffer tiene varias cuentas de TikTok ({}). Pon la tuya en CHANNEL_HANDLE.", names.join(", "));
    };
    let since = gsd(&cred(), "desde", &now_iso());
    save(&json!({"key": key, "org": org, "channel": channel, "cuenta": name, "desde": since}))?;
    Ok(status())
}

pub fn disconnect() -> Result<()> {
    save(&json!({}))
}

pub fn connected() -> bool {
    gb(&cred(), "channel")
}

pub fn active() -> bool {
    let c = cred();
    gb(&c, "channel") && !gb(&c, "pausado")
}

pub fn set_active(on: bool) -> Result<()> {
    let mut c = cred();
    if on && gb(&c, "pausado") {
        c["desde"] = json!(now_iso()); // no recupera lo de la pausa
    }
    c["pausado"] = json!(!on);
    save(&c)
}

/// Comprueba que la clave sirve y que la cuenta sigue conectada en Buffer.
pub fn check() -> Result<String> {
    let c = cred();
    let d = gql(Q_CHANNELS, json!({"id": c["org"]}), &gs(&c, "key"))?;
    arr(&d, "channels")
        .iter()
        .find(|x| x["id"] == c["channel"])
        .map(|x| gs(x, "name"))
        .ok_or_else(|| account("La cuenta de TikTok ya no está conectada en Buffer."))
}

fn posts(clip: &Value) -> impl Iterator<Item = &Value> {
    arr(clip, "publish_log").iter().filter(|l| gs(l, "platform") == "tiktok")
}

fn sent_since(queue: &[Value], minutes: i64) -> usize {
    let from = iso(Local::now() - chrono::Duration::minutes(minutes));
    queue.iter().flat_map(posts).filter(|l| gb(l, "ok") && gs(l, "at") > from).count()
}

pub fn account_name() -> String {
    gs(&cred(), "cuenta")
}

pub fn status() -> Value {
    let q = load_queue();
    let on = connected();
    json!({
        "conectado": on, "cuenta": account_name(), "hoy": sent_since(&q, 1440), "max": MAX_DIA,
        "pendientes": if on { pending(&q).len() } else { 0 },
    })
}

// --- Publicación ----------------------------------------------------------------

/// Texto + hashtags, con un máximo de 5 (los obligatorios van primero).
pub fn caption(clip: &Value) -> String {
    let text = gsd(clip, "description", &gs(clip, "title")).trim().to_string();
    let tag = re!(r"#\w+");
    let null = Value::Null;
    let camp = clip.get("campaign").unwrap_or(&null);
    let mut order: Vec<String> = vec![];
    for t in tag.find_iter(&text).map(|m| m.as_str().to_string()).chain(strs(clip, "hashtags")) {
        let t = if t.starts_with('#') { t } else { format!("#{t}") };
        let low = t.to_lowercase();
        if low != "#shorts" && !order.iter().any(|o| o.to_lowercase() == low) {
            order.push(t);
        }
    }
    let mut req: Vec<String> = strs(camp, "hashtags").iter().map(|h| h.to_lowercase()).collect();
    req.extend(tag.find_iter(&gs(camp, "caption_extra")).map(|m| m.as_str().to_lowercase()));
    order.sort_by_key(|t| !req.contains(&t.to_lowercase()));
    order.truncate(MAX_HASHTAGS);
    let tags = order.join(" ");
    let bare = tag.replace_all(&text, "");
    let body = re!(r"[ \t]+").replace_all(&bare, " ").trim().to_string();
    let room = MAX_TEXTO.saturating_sub(tags.chars().count() + 2);
    format!("{}\n{tags}", cut(&body, room)).trim().to_string()
}

/// Sube el video a Buffer, lo publica ya en TikTok y espera la confirmación.
pub fn publish(video: &Path, clip: &Value) -> Result<Value> {
    let c = cred();
    let (key, org, channel) = (gs(&c, "key"), gs(&c, "org"), gs(&c, "channel"));
    if channel.is_empty() {
        return Err(account("TikTok no está conectado."));
    }
    if sent_since(&load_queue(), 1440) >= MAX_DIA {
        return Err(account(format!("Tope de {MAX_DIA} videos de TikTok en 24 h.")));
    }
    let data = std::fs::read(video)?;
    if data.len() > 100 << 20 {
        bail!("El video pasa de 100 MB.");
    }
    let meta = format!("filename {},organizationId {}", STANDARD.encode(fname(video)), STANDARD.encode(&org));
    let asset = send(
        "https://uploads.buffer.com/uploads",
        &data,
        &[
            ("Tus-Resumable", "1.0.0"),
            ("Content-Type", "application/offset+octet-stream"),
            ("Upload-Metadata", &meta),
            ("Upload-Length", &data.len().to_string()),
        ],
        &key,
        600,
    )?;
    if !gb(&asset, "id") {
        bail!("Buffer no guardó el video.");
    }
    let mut input = json!({
        "channelId": channel, "text": caption(clip), "schedulingType": "automatic", "mode": "shareNow",
        "assets": [{"video": {"id": asset["id"], "metadata": {"thumbnailOffset": 1500}}}],
    });
    if gb(clip, "campaign") {
        // Clip pagado: TikTok y la FTC piden declararlo como colaboración
        input["metadata"] = json!({"tiktok": {"isBrandedContent": true}});
    }
    let res = gql(
        "mutation($input: CreatePostInput!) { createPost(input: $input) { ... on PostActionSuccess { post { id } } ... on MutationError { message } } }",
        json!({"input": input}),
        &key,
    )?;
    let res = &res["createPost"];
    let id = gs(&res["post"], "id");
    if id.is_empty() {
        bail!("Buffer no aceptó la publicación: {}", gsd(res, "message", "sin detalle"));
    }
    // Desde aquí la publicación existe: nunca se reintenta, para no duplicarla
    for _ in 0..18 {
        std::thread::sleep(std::time::Duration::from_secs(5));
        let q = "query($id: PostId!) { post(input: { id: $id }) { status externalLink error { message } } }";
        let Ok(d) = gql(q, json!({"id": id}), &key) else { continue };
        let p = &d["post"];
        match gs(p, "status").as_str() {
            "error" => bail!("TikTok rechazó el video: {}", gsd(&p["error"], "message", "sin detalle")),
            "sent" => return Ok(json!({"id": id, "url": gs(p, "externalLink"), "estado": "publicado"})),
            _ => {}
        }
    }
    Ok(json!({"id": id, "url": "", "estado": "enviado"}))
}

/// Clips normales ya publicados desde que se conectó TikTok y que aún no están ahí.
pub fn pending(queue: &[Value]) -> Vec<Value> {
    let since = gsd(&cred(), "desde", "9");
    let rules = publisher::Rules::load();
    let mut out: Vec<Value> = queue
        .iter()
        .filter(|c| {
            !gb(c, "campaign")
                && gs(c, "status") == "publicado"
                && gs(c, "created_at") >= since
                && !posts(c).any(|l| gb(l, "ok"))
                && posts(c).filter(|l| gs(l, "mode") == "error").count() < 2
                && Path::new(&gs(c, "video_path")).is_file()
                && !rules.blocked(c).contains("tiktok")
        })
        .cloned()
        .collect();
    out.sort_by(|a, b| gf(b, "score").total_cmp(&gf(a, "score")));
    out
}

/// Publica en TikTok los clips que falten. Con separación, de uno en uno. Devuelve (enviados, error).
pub fn send_pending(log: &Logger, gap_min: i64) -> (usize, String) {
    let (mut sent, mut error) = (0, String::new());
    if !active() {
        return (0, error);
    }
    let queue = load_queue();
    let mut free = MAX_DIA.saturating_sub(sent_since(&queue, 1440));
    if gap_min > 0 {
        free = if sent_since(&queue, gap_min) > 0 { 0 } else { free.min(1) };
    }
    for clip in pending(&queue).into_iter().take(free) {
        let id = gs(&clip, "clip_id");
        let mut entry = json!({"platform": "tiktok", "mode": "live", "ok": true});
        match publish(Path::new(&gs(&clip, "video_path")), &clip) {
            Ok(r) => {
                publisher::merge(&mut entry, &r);
                sent += 1;
            }
            Err(e) => {
                error = cut(&e.to_string(), 200);
                log.log("error", format!("TikTok {id}: {error}"));
                if is_account(&e) {
                    break;
                }
                publisher::merge(&mut entry, &json!({"mode": "error", "ok": false, "error": error}));
            }
        }
        entry["at"] = json!(now_iso());
        if gb(&entry, "ok") {
            log.log("publicador", format!("✓ TikTok: {id} {}", gs(&entry, "url")));
        }
        if let Err(e) = edit_clip(&id, |c| publisher::add_logs(c, vec![entry])) {
            // Sin registro se volvería a subir: mejor parar aquí
            error = e.to_string();
            log.log("error", format!("TikTok {id}: {error}"));
            break;
        }
    }
    (sent, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texto_con_cinco_hashtags() {
        let c = json!({
            "description": "Mira  esto #uno #dos #Shorts", "hashtags": ["tres", "#cuatro", "#UNO", "#cinco", "#ad"],
            "campaign": {"hashtags": ["#ad"]},
        });
        assert_eq!(caption(&c), "Mira esto\n#ad #uno #dos #tres #cuatro");
    }
}
