//! Agente 2: descarga con yt-dlp o importa un archivo local.
use crate::config::*;
use crate::radar::Candidate;
use crate::util::*;
use crate::{re, sv};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use unicode_normalization::UnicodeNormalization;

pub const VIDEO_EXTS: [&str; 4] = ["mp4", "mkv", "webm", "mov"];

pub fn sha10(s: &str) -> String {
    Sha1::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect::<String>()[..10].to_string()
}

pub fn slug(text: &str) -> String {
    let norm: String = text.nfkd().filter(char::is_ascii).collect::<String>().to_lowercase();
    let s = re!(r"[^a-z0-9]+").replace_all(&norm, "_").trim_matches('_').to_string();
    let s = cut(&s, 28).trim_matches('_').to_string();
    if s.is_empty() { "directo".into() } else { s }
}

fn plain(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

fn is_yt_id(s: &str) -> bool {
    re!(r"^[A-Za-z0-9_-]{11}$").is_match(s)
}

fn match_streamer(name: &str) -> Option<Value> {
    let t = plain(name);
    if t.is_empty() {
        return None;
    }
    let all = load_streamers();
    let keys = |s: &Value| ["id", "name", "handle"].map(|k| plain(&gs(s, k)));
    all.iter()
        .find(|s| keys(s).contains(&t)) // primero, coincidencia exacta
        .or_else(|| all.iter().find(|s| keys(s).iter().any(|c| !c.is_empty() && (t.contains(c.as_str()) || c.contains(&t)))))
        .cloned()
}

fn at(h: &str) -> String {
    if h.starts_with('@') { h.to_string() } else { format!("@{h}") }
}

fn tags_or(list: Vec<String>, d: &[&str]) -> Vec<String> {
    if list.is_empty() { d.iter().map(|s| s.to_string()).collect() } else { list }
}

/// Nombre real, cuenta y título de una carpeta de descargas.
pub fn folder_meta(folder: &Path) -> Value {
    let meta = read_json(&folder.join("metadata.json")).unwrap_or(json!({}));
    let info = read_json(&folder.join("source.info.json")).unwrap_or(json!({}));
    let fname = fname(folder);
    let last = fname.rsplit('_').next().unwrap_or("").to_string();
    let vid = gsd(&meta, "id", &gsd(&info, "id", &last)).trim().to_string();

    let mut up = gs(&meta, "streamer_name").trim().to_string();
    if up.is_empty() || up == fname || (is_yt_id(&up) && up == vid) {
        up = gsd(&info, "uploader", &gs(&info, "channel")).trim().to_string();
    }
    let (sid, name, handle, tags);
    if let Some(m) = match_streamer(&up) {
        sid = gsd(&m, "id", &slug(&up));
        name = gsd(&m, "name", &up);
        handle = gsd(&m, "handle", &format!("@{sid}"));
        let t = strs(&meta, "tags");
        tags = tags_or(if t.is_empty() { strs(&m, "tags") } else { t }, &[&sid, "clips"]);
    } else {
        name = if up.is_empty() { "Directo".into() } else { up };
        sid = gsd(&meta, "streamer_id", &slug(&name));
        let mut h = gsd(&meta, "handle", &format!("@{}", slug(&name)));
        if h == "@" || (!vid.is_empty() && slug(&vid) == slug(h.trim_start_matches('@'))) {
            h = format!("@{}", slug(&name));
        }
        handle = h;
        tags = tags_or(strs(&meta, "tags"), &[&sid, "clips", "hoytambien"]);
    }
    let mut title = gs(&meta, "title").trim().to_string();
    if title.is_empty() || title.to_lowercase() == "source" || title == fname {
        title = gs(&info, "title").trim().to_string();
    }
    if title.is_empty() {
        title = fname.clone();
    }
    let dur = gf(&meta, "duration");
    json!({
        "id": vid, "streamer_id": sid, "streamer_name": name, "handle": at(&handle), "title": title,
        "url": gsd(&meta, "url", &gs(&info, "webpage_url")).trim(), "tags": tags,
        "is_demo": gb(&meta, "is_demo") || fname.starts_with("demo-"),
        "duration": if dur > 0.0 { dur } else { gf(&info, "duration") },
    })
}

fn mmss(sec: f64) -> String {
    let s = sec.max(0.0).round() as i64;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m:02}:{s:02}") }
}

/// Video 16:9 sintético con picos de audio, para probar el flujo sin descargar nada.
pub fn demo_video(out: &Path, secs: u32, log: &Logger) -> Result<()> {
    std::fs::create_dir_all(out.parent().unwrap())?;
    let audio = "0.08*sin(2*PI*220*t)+0.65*sin(2*PI*440*t)*between(t,10,16)\
                 +0.70*sin(2*PI*520*t)*between(t,32,39)+0.68*sin(2*PI*390*t)*between(t,56,63)";
    log.log("descarga", format!("Creando video de prueba local ({secs} s)..."));
    let a = sv![
        "-y", "-f", "lavfi", "-i", format!("testsrc2=size=1280x720:rate=30:duration={secs}"),
        "-f", "lavfi", "-i", format!("aevalsrc='{audio}':s=44100:d={secs}"),
        "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-c:a", "aac", "-shortest", ps(out),
    ];
    let o = run(&mut args(&ffmpeg()?, &a), None, 120)?;
    if !o.ok {
        bail!("Error creando video demo: {}", tail(&o.stderr, 300));
    }
    Ok(())
}

pub fn download_stream(c: &Candidate, s: &Settings, log: &Logger) -> Result<(PathBuf, Value)> {
    let legacy = downloads().join(&c.id);
    let dir = if c.is_demo || legacy.exists() {
        legacy
    } else {
        downloads().join(format!("{}_{}", slug(&c.streamer_name), c.id))
    };
    std::fs::create_dir_all(&dir)?;
    let meta_path = dir.join("metadata.json");
    let mut meta = c.to_value();

    if c.is_demo {
        let v = dir.join("source.mp4");
        if !v.exists() {
            demo_video(&v, 75, log)?;
        }
        meta["video_path"] = json!(ps(&v));
        write_json(&meta_path, &meta)?;
        log.log("descarga", "Video demo listo: source.mp4");
        return Ok((v, meta));
    }

    // Antes de descargar, para que el panel muestre nombre y título desde el inicio
    write_json(&meta_path, &meta)?;
    let yt = find_bin("yt-dlp")
        .ok_or_else(|| anyhow!("yt-dlp no está instalado. Ejecuta 'Instalar dependencias.command' para descargar enlaces."))?;
    let tmpl = ps(&dir.join("source.%(ext)s"));
    let mut max_sec = (s.max_download_minutes * 60).max(60);
    let h = s.download_max_height;
    let a = if c.kind == "vivo" {
        // Directo al aire: se graba en tiempo real lo que está pasando ahora
        max_sec = max_sec.min(30 * 60);
        sv![
            "--no-playlist", "--newline", "--no-live-from-start", "-f", format!("best[height<={h}]/best"),
            "--downloader", "ffmpeg", "--downloader-args", format!("ffmpeg_o:-t {max_sec}"),
            "--no-part", "--write-info-json", "-o", tmpl, c.url,
        ]
    } else {
        sv![
            "--no-playlist", "--newline", "--progress", "--merge-output-format", "mp4",
            "-f", format!("bestvideo[height<={h}][ext=mp4]+bestaudio[ext=m4a]/best[height<={h}]/best"),
            "--download-sections", format!("*0-{max_sec}"), "--write-info-json", "-o", tmpl, c.url,
        ]
    };
    let name = &c.streamer_name;
    log.log("descarga", format!("Descargando hasta {} min de {name}...", max_sec / 60));
    let prog = |percent: f64, detail: &str, speed: &str, eta: &str| {
        write_progress(Prog { active: true, stage: "descarga", percent: Some(percent), detail, speed, eta, streamer: name, reset: false })
    };
    prog(0.0, &format!("Iniciando descarga de {name}..."), "", "");
    let target = if c.duration > 30.0 { c.duration.min(max_sec as f64) } else { max_sec as f64 };

    // stdout y stderr por el mismo canal, para ver el avance de yt-dlp y de ffmpeg
    let (rd, wr) = std::io::pipe()?;
    let mut cmd = args(&yt, &a);
    cmd.stdin(Stdio::null()).stdout(wr.try_clone()?).stderr(wr);
    let mut child = cmd.spawn()?;
    drop(cmd); // cierra nuestra punta de escritura
    let mut last_lines: VecDeque<String> = VecDeque::new();
    let mut milestone = -1i64;
    let mut last_write: Option<Instant> = None;
    let mut mark = |pct: f64, extra: String| {
        let m = (pct / 10.0) as i64 * 10;
        if m >= 10 && m > milestone {
            milestone = m;
            log.log("descarga", format!("Progreso: {pct:.1}%{extra}"));
        }
    };
    let more = |speed: &str, eta: &str| {
        let mut e = String::new();
        if !speed.is_empty() {
            e += &format!(" · {speed}");
        }
        if !eta.is_empty() {
            e += &format!(" · ETA {eta}");
        }
        e
    };
    // ffmpeg separa su avance con \r; yt-dlp con \n
    for raw in Lines(BufReader::new(rd)) {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        last_lines.push_back(line.to_string());
        if last_lines.len() > 40 {
            last_lines.pop_front();
        }
        if let Some(m) = re!(
            r"\[download\]\s+(\d+(?:\.\d+)?)%(?:\s+of\s+~?\s*[\d.]+\s*\w+)?(?:\s+at\s+([\d.]+\s*\w+/s))?(?:\s+ETA\s+([\d:]+))?"
        )
        .captures(line)
        {
            let g = |i| m.get(i).map_or("", |x| x.as_str().trim());
            let pct = g(1).parse::<f64>().unwrap_or(0.0).min(100.0);
            prog(pct, &format!("Descargando {name}"), g(2), g(3));
            mark(pct, more(g(2), g(3)));
        } else if let Some(t) = re!(r"time=(\d+):(\d+):(\d+(?:\.\d+)?)").captures(line) {
            let n = |i: usize| t[i].parse::<f64>().unwrap_or(0.0);
            let el = n(1) * 3600.0 + n(2) * 60.0 + n(3);
            let pct = (el / target.max(1.0) * 100.0).clamp(0.5, 99.5);
            let spd = re!(r"speed=\s*([\d.]+)x").captures(line).and_then(|x| x[1].parse::<f64>().ok()).filter(|x| *x > 0.01);
            let speed = spd.map(|x| format!("{x:.1}x")).unwrap_or_default();
            let eta = spd.map(|x| mmss((target - el).max(0.0) / x)).unwrap_or_default();
            if last_write.is_none_or(|w| w.elapsed() >= Duration::from_millis(800)) {
                last_write = Some(Instant::now());
                prog(pct, &format!("Descargando {name} ({} / {})", mmss(el), mmss(target)), &speed, &eta);
            }
            mark(pct, format!(" ({}/{}){}", mmss(el), mmss(target), more(&speed, &eta)));
        } else if line.contains("[Merger]") {
            prog(99.5, &format!("Uniendo audio y video de {name}..."), "", "");
        }
    }
    if !child.wait()?.success() {
        let l: Vec<_> = last_lines.iter().rev().take(6).rev().cloned().collect();
        bail!("yt-dlp falló: {}", tail(&l.join(" | "), 400));
    }
    prog(100.0, &format!("Descarga completada: {name}"), "", "");

    let video = find_source(&dir).ok_or_else(|| anyhow!("No se encontró el video descargado en {}", dir.display()))?;
    let info = read_json(&dir.join("source.info.json")).unwrap_or(json!({}));
    if gb(&info, "title") {
        meta["title"] = info["title"].clone();
    }
    if gb(&info, "uploader") && !gb(&meta, "streamer_name") {
        meta["streamer_name"] = info["uploader"].clone();
    }
    if gb(&info, "duration") {
        meta["duration"] = json!(gf(&info, "duration"));
    }
    meta["video_path"] = json!(ps(&video));
    write_json(&meta_path, &meta)?;
    log.log("descarga", format!("Descargado: {}", fname(&video)));
    Ok((video, meta))
}

/// Líneas terminadas en \n o en \r.
struct Lines<R>(R);
impl<R: BufRead> Iterator for Lines<R> {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        let mut out = Vec::new();
        loop {
            let buf = self.0.fill_buf().ok()?;
            if buf.is_empty() {
                return (!out.is_empty()).then(|| String::from_utf8_lossy(&out).into_owned());
            }
            if let Some(i) = buf.iter().position(|b| *b == b'\n' || *b == b'\r') {
                out.extend_from_slice(&buf[..i]);
                self.0.consume(i + 1);
                return Some(String::from_utf8_lossy(&out).into_owned());
            }
            let n = buf.len();
            out.extend_from_slice(buf);
            self.0.consume(n);
        }
    }
}

/// El video `source.*` de una carpeta de descargas.
pub fn find_source(dir: &Path) -> Option<PathBuf> {
    let v: Vec<PathBuf> =
        ls(dir).into_iter().filter(|p| stem(p) == "source" && VIDEO_EXTS.contains(&ext(p).as_str())).collect();
    v.iter().find(|p| ext(p) == "mp4").or(v.first()).cloned()
}

pub fn import_local(file: &Path, streamer: &str, log: &Logger) -> Result<(Candidate, PathBuf, Value)> {
    if !file.exists() {
        bail!("No existe el archivo: {}", file.display());
    }
    let parent = file.parent().unwrap_or(Path::new("."));
    let dm = folder_meta(parent);
    let folder = fname(parent);
    let req = streamer.trim();
    let (name, sid, handle, tags);
    if req.is_empty() || req.to_lowercase() == "local" || req == folder || is_yt_id(req) {
        (name, sid, handle, tags) = (gs(&dm, "streamer_name"), gs(&dm, "streamer_id"), gs(&dm, "handle"), strs(&dm, "tags"));
    } else if let Some(m) = match_streamer(req) {
        name = gsd(&m, "name", req);
        sid = gsd(&m, "id", &slug(&name));
        handle = gsd(&m, "handle", &format!("@{sid}"));
        tags = tags_or(strs(&m, "tags"), &[&sid, "clips"]);
    } else {
        name = req.to_string();
        sid = slug(req);
        handle = format!("@{sid}");
        tags = tags_or(vec![], &[&sid, "clips", "hoytambien"]);
    }
    let full = resolve(file);
    let src_id = gs(&dm, "id");
    let good = !src_id.is_empty() && ((!src_id.starts_with("local-") && src_id != folder) || is_yt_id(&src_id));
    let id = format!("{}_{}", slug(&name), if good { src_id.clone() } else { sha10(&ps(&full)) });
    let t = gs(&dm, "title");
    let title = if !t.is_empty() && t != folder { t } else { stem(file) };
    let c = Candidate {
        id,
        title: title.clone(),
        url: ps(&full),
        streamer_id: sid,
        streamer_name: name.clone(),
        handle: at(&handle),
        platform: "local".into(),
        duration: gf(&dm, "duration"),
        tags,
        kind: "directo".into(),
        ..Default::default()
    };
    let mut meta = c.to_value();
    meta["video_path"] = json!(ps(&full));
    meta["source_video_id"] = json!(src_id);
    log.log("descarga", format!("Archivo local importado: {name} — {}", cut(&title, 60)));
    Ok((c, full, meta))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nombres_de_carpeta() {
        assert_eq!(slug("Canal de Ñandú 3"), "canal_de_nandu_3");
        assert_eq!(slug("¡Ñoño & Cía!"), "nono_cia");
        assert_eq!(slug("日本"), "directo");
        assert_eq!((mmss(75.4), mmss(3725.0)), ("01:15".into(), "1:02:05".into()));
    }

    #[test]
    fn lineas_con_retorno() {
        let v: Vec<_> = Lines(std::io::Cursor::new(b"uno\rdos\r\ntres")).collect();
        assert_eq!(v, ["uno", "dos", "", "tres"]);
    }
}
