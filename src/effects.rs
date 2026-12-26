//! Efectos por clip: zoom en momentos, círculos y flechas, y diseños para streamers con cámara.
//! Coordenadas de 0 a 1 sobre el cuadro original (16:9); tiempos en segundos desde el inicio del clip.
use crate::config::*;
use crate::draw::{self, Color};
use crate::util::*;
use crate::{clipper, haar, sv};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tiny_skia::{FillRule, PathBuilder};

const DEFAULT_COLOR: &str = "#FFE844";

fn default_cam() -> Value {
    json!({"x": 0.70, "y": 0.0, "w": 0.30, "h": 0.32})
}

fn clamp(v: &Value, k: &str, lo: f64, hi: f64, d: f64) -> f64 {
    v.get(k).and_then(num).filter(|f| !f.is_nan()).map_or(d, |f| f.min(hi).max(lo))
}

fn by_t(a: &Value, b: &Value) -> std::cmp::Ordering {
    gf(a, "t").total_cmp(&gf(b, "t"))
}

/// Limpia y valida los efectos que llegan del panel.
pub fn normalize(raw: &Value, clip_duration: f64) -> Value {
    let dur = if clip_duration == 0.0 { 600.0 } else { clip_duration.max(1.0) };
    let mut layout = gsd(raw, "layout", "normal").trim().to_lowercase();
    if !["normal", "split", "cam_big"].contains(&layout.as_str()) {
        layout = "normal".into();
    }
    let mut cam = Value::Null;
    if let Some(c) = raw.get("cam").filter(|c| c.is_object()) {
        let (w, h) = (clamp(c, "w", 0.05, 1.0, 0.3), clamp(c, "h", 0.05, 1.0, 0.3));
        let (x, y) = (clamp(c, "x", 0.0, 1.0 - w, 0.7), clamp(c, "y", 0.0, 1.0 - h, 0.0));
        cam = json!({"x": round(x, 4), "y": round(y, 4), "w": round(w, 4), "h": round(h, 4)});
    }
    if layout != "normal" && cam.is_null() {
        cam = default_cam();
    }

    let mut zooms: Vec<Value> = arr(raw, "zooms")
        .iter()
        .filter(|z| z.is_object())
        .map(|z| {
            let t = clamp(z, "t", 0.0, dur, 0.0);
            let d = clamp(z, "dur", 0.5, 30.0, 2.5).min((dur - t).max(0.5));
            json!({
                "t": round(t, 2), "dur": round(d, 2),
                "x": round(clamp(z, "x", 0.0, 1.0, 0.5), 4), "y": round(clamp(z, "y", 0.0, 1.0, 0.5), 4),
                "scale": round(clamp(z, "scale", 1.1, 3.0, 1.6), 2),
            })
        })
        .collect();
    zooms.sort_by(by_t);
    // Un zoom termina cuando empieza el siguiente
    for i in 1..zooms.len() {
        let t = gf(&zooms[i], "t");
        let prev = &mut zooms[i - 1];
        if t < gf(prev, "t") + gf(prev, "dur") {
            prev["dur"] = json!(round((t - gf(prev, "t")).max(0.5), 2));
        }
    }
    zooms.truncate(20);

    let mut marks: Vec<Value> = arr(raw, "marks")
        .iter()
        .filter_map(|m| {
            let kind = gsd(m, "type", "circle").to_lowercase();
            if !m.is_object() || !["circle", "arrow"].contains(&kind.as_str()) {
                return None;
            }
            let t = clamp(m, "t", 0.0, dur, 0.0);
            let d = clamp(m, "dur", 0.4, 30.0, 2.0).min((dur - t).max(0.4));
            let mut color = gsd(m, "color", DEFAULT_COLOR);
            if !color.starts_with('#') || color.len() != 7 {
                color = DEFAULT_COLOR.into();
            }
            Some(json!({
                "t": round(t, 2), "dur": round(d, 2), "type": kind,
                "x": round(clamp(m, "x", 0.0, 1.0, 0.5), 4), "y": round(clamp(m, "y", 0.0, 1.0, 0.5), 4),
                "size": round(clamp(m, "size", 0.06, 0.6, 0.22), 3), "color": color,
            }))
        })
        .collect();
    marks.sort_by(by_t);
    marks.truncate(20);
    json!({"layout": layout, "cam": cam, "focus_x": round(clamp(raw, "focus_x", 0.0, 1.0, 0.5), 3), "zooms": zooms, "marks": marks})
}

pub fn has_effects(fx: &Value) -> bool {
    gb(fx, "zooms") || gb(fx, "marks") || gsd(fx, "layout", "normal") != "normal"
}

fn probe(p: &Path, entries: &str, fmt: &str) -> String {
    let Some(bin) = find_bin("ffprobe") else { return String::new() };
    let a = sv!["-v", "error", "-select_streams", "v:0", "-show_entries", entries, "-of", fmt, ps(p)];
    run(&mut args(&bin, &a), None, 30).map(|o| o.text().trim().to_string()).unwrap_or_default()
}

pub fn probe_dims(p: &Path) -> (i64, i64) {
    let t = probe(p, "stream=width,height", "csv=p=0:s=x");
    let mut it = t.lines().next().unwrap_or("").split('x').map(|v| v.parse().ok());
    match (it.next().flatten(), it.next().flatten()) {
        (Some(w), Some(h)) => (w, h),
        _ => (1280, 720),
    }
}

pub fn probe_fps(p: &Path) -> f64 {
    let t = probe(p, "stream=r_frame_rate", "default=noprint_wrappers=1:nokey=1");
    let (n, d) = t.split_once('/').unwrap_or((&t, "1"));
    let f = n.parse::<f64>().unwrap_or(0.0) / d.parse::<f64>().unwrap_or(1.0);
    if (5.0..=120.0).contains(&f) { f } else { 30.0 }
}

// --- Círculos y flechas ---------------------------------------------------------

fn hex(c: &str) -> Color {
    let h = c.trim_start_matches('#');
    let p = |i: usize| h.get(i..i + 2).and_then(|x| u8::from_str_radix(x, 16).ok());
    match (p(0), p(2), p(4)) {
        (Some(r), Some(g), Some(b)) => [r, g, b, 255],
        _ => draw::YELLOW,
    }
}

fn circle_png(out: &Path, diameter: i64, color: Color) -> anyhow::Result<(i64, i64)> {
    let d = diameter.max(40) as f32;
    let st = (d as i64 / 14).max(6) as f32;
    let pad = st * 2.0;
    let size = (d + pad * 2.0) as u32;
    let mut glow = draw::blank(size, size);
    draw::ring(&mut glow, pad, pad, d, st * 2.0, [color[0], color[1], color[2], 170]);
    let mut img = draw::blank(size, size);
    draw::over(&mut img, &draw::blur(&glow, st * 0.9), 0, 0);
    draw::ring(&mut img, pad - 2.0, pad - 2.0, d + 4.0, st + 4.0, [0, 0, 0, 200]);
    draw::ring(&mut img, pad, pad, d, st, color);
    img.save(out)?;
    Ok((size as i64 / 2, size as i64 / 2))
}

/// Flecha que apunta en la dirección dada. Devuelve dónde quedó la punta.
fn arrow_png(out: &Path, length: i64, color: Color, dir: (f32, f32)) -> anyhow::Result<(i64, i64)> {
    let l = length.max(60) as f32;
    let shaft = (l / 9.0).floor().max(10.0);
    let (head_len, head_w) = ((l * 0.38).floor(), (shaft * 3.2).floor());
    let n = dir.0.hypot(dir.1);
    let (c, s) = (dir.0 / n, dir.1 / n);
    let (hx, hs, hh) = (l / 2.0, shaft / 2.0, head_w / 2.0);
    let neck = hx - head_len;
    let pts: Vec<(f32, f32)> = [(-hx, -hs), (neck, -hs), (neck, -hh), (hx, 0.0), (neck, hh), (neck, hs), (-hx, hs)]
        .iter()
        .map(|(x, y)| (x * c - y * s, x * s + y * c))
        .collect();
    let m = 10.0;
    let ext = |f: fn(&(f32, f32)) -> f32| pts.iter().map(f).map(f32::abs).fold(0.0, f32::max);
    let (hw, hh2) = ((ext(|p| p.0) + m).ceil(), (ext(|p| p.1) + m).ceil());
    let mut b = PathBuilder::new();
    for (i, (x, y)) in pts.iter().enumerate() {
        if i == 0 { b.move_to(x + hw, y + hh2) } else { b.line_to(x + hw, y + hh2) }
    }
    b.close();
    let mut img = draw::blank((hw * 2.0) as u32, (hh2 * 2.0) as u32);
    if let Some(p) = b.finish() {
        draw::fill(&mut img, &p, FillRule::Winding, color);
        draw::stroke(&mut img, &p, 4.0, [0, 0, 0, 230]);
    }
    img.save(out)?;
    Ok(((pts[3].0 + hw) as i64, (pts[3].1 + hh2) as i64))
}

// --- Zoom -------------------------------------------------------------------------

/// Expresiones de zoompan con entrada y salida suaves.
fn zoom_exprs(zooms: &[Value]) -> (String, String, String) {
    let (mut z, mut cx, mut cy) = (String::new(), "0.5".to_string(), "0.5".to_string());
    for zm in zooms.iter().rev() {
        let (a, b, s) = (gf(zm, "t"), gf(zm, "t") + gf(zm, "dur"), gf(zm, "scale"));
        let r = 0.35f64.min((b - a) / 2.0);
        let p = format!("clip(min((it-{a:.3})/{r:.3},({b:.3}-it)/{r:.3}),0,1)");
        let f = format!("if(between(it,{a:.3},{b:.3}),1+{:.3}*({p}*{p}*(3-2*{p})),1)", s - 1.0);
        z = if z.is_empty() { f } else { format!("max({z},{f})") };
        cx = format!("if(between(it,{a:.3},{b:.3}),{:.4},{cx})", gf(zm, "x"));
        cy = format!("if(between(it,{a:.3},{b:.3}),{:.4},{cy})", gf(zm, "y"));
    }
    (z, format!("clip({cx}*iw-iw/zoom/2,0,iw-iw/zoom)"), format!("clip({cy}*ih-ih/zoom/2,0,ih-ih/zoom)"))
}

/// Entradas, filtros y etiqueta final de los énfasis y zooms. `first` es el número de la primera entrada nueva.
pub fn filters(raw: &Path, fx: &Value, work: &Path, first: usize) -> Option<(Vec<String>, Vec<String>, String)> {
    let (zooms, marks) = (arr(fx, "zooms"), arr(fx, "marks"));
    if zooms.is_empty() && marks.is_empty() {
        return None;
    }
    let (w, h) = probe_dims(raw);
    let (w, h) = (w - w % 2, h - h % 2);
    let fps = probe_fps(raw);
    let mut inputs: Vec<String> = vec![];
    let mut chains: Vec<String> = vec![];
    let mut cur = "[0:v]".to_string();
    let mut idx = first - 1;
    for (i, m) in marks.iter().enumerate() {
        let png = work.join(format!("mark_{i}.png"));
        let (px, py) = (gf(m, "x") * w as f64, gf(m, "y") * h as f64);
        let color = hex(&gs(m, "color"));
        let size = gf(m, "size") * h as f64;
        let tip = if gs(m, "type") == "circle" {
            circle_png(&png, size as i64, color)
        } else {
            // La flecha entra desde el lado con más espacio y la punta toca el objetivo
            let side = |v: f64| if v > 0.5 { 1.0 } else { -1.0 };
            arrow_png(&png, (size * 1.3) as i64, color, (side(gf(m, "x")), side(gf(m, "y")) * 0.75))
        };
        let Ok((tx, ty)) = tip else { continue };
        idx += 1;
        inputs.extend(sv!["-loop", "1", "-framerate", format!("{fps:.3}"), "-i", ps(&png)]);
        let (a, b) = (gf(m, "t"), gf(m, "t") + gf(m, "dur"));
        chains.push(format!(
            "[{idx}:v]format=rgba,fade=in:st={a:.2}:d=0.18:alpha=1,fade=out:st={:.2}:d=0.2:alpha=1[mk{idx}]",
            (b - 0.2).max(a)
        ));
        chains.push(format!(
            "{cur}[mk{idx}]overlay={}:{}:shortest=1:enable='between(t,{a:.2},{b:.2})'[vm{idx}]",
            px as i64 - tx,
            py as i64 - ty
        ));
        cur = format!("[vm{idx}]");
    }
    if !zooms.is_empty() {
        let (z, x, y) = zoom_exprs(zooms);
        // Se amplía antes de zoompan para que el movimiento no salte de píxel en píxel
        chains.push(format!(
            "{cur}scale={}:{}:flags=bicubic,zoompan=z='{z}':x='{x}':y='{y}':d=1:s={w}x{h}:fps={fps:.3},setsar=1[vz]",
            w * 2,
            h * 2
        ));
        cur = "[vz]".into();
    }
    (!chains.is_empty()).then_some((inputs, chains, cur))
}

/// Corte nuevo con énfasis y zooms. Si falla, el editor sigue con el corte original.
pub fn apply(raw: &Path, out: &Path, fx: &Value, log: &Logger) -> bool {
    let (zooms, marks) = (arr(fx, "zooms"), arr(fx, "marks"));
    let (Ok(ff), Ok(work)) = (ffmpeg(), tempfile::tempdir()) else { return false };
    let Some((inputs, chains, cur)) = filters(raw, fx, work.path(), 1) else { return false };
    let mut a = sv!["-y", "-i", ps(raw)];
    a.extend(inputs);
    a.extend(sv![
        "-filter_complex", chains.join(";"), "-map", cur, "-map", "0:a?", "-c:v", "libx264", "-preset", "veryfast",
        "-crf", "20", "-pix_fmt", "yuv420p", "-c:a", "copy", ps(out),
    ]);
    let err = match run_heavy(&ff, &a, 600) {
        Ok(o) if o.ok && out.exists() => {
            log.log("editor", format!("Efectos aplicados: {} zoom(s), {} énfasis", zooms.len(), marks.len()));
            return true;
        }
        Ok(o) => tail(&o.stderr, 260),
        Err(e) => e.to_string(),
    };
    log.log("editor", format!("No se pudieron aplicar zoom/énfasis: {err}"));
    rm(out);
    false
}

// --- Diseños para streamers ----------------------------------------------------------

pub struct Positions {
    pub badge: String,
    pub caption: String,
    /// Sitios por los que pasa la marca de agua, y el del logo fijo de una campaña.
    pub wm: [String; 4],
    pub wm_fixed: String,
    pub sub_y: String,
}

fn cam_crop(c: &Value) -> String {
    format!(
        "crop=w='trunc(iw*{:.4}/2)*2':h='trunc(ih*{:.4}/2)*2':x='iw*{:.4}':y='ih*{:.4}'",
        gf(c, "w"), gf(c, "h"), gf(c, "x"), gf(c, "y")
    )
}

/// Filtro que termina en [v0] y las posiciones de cada elemento.
pub fn layout_filter(fx: &Value, (sw, sh): (i64, i64), main: &str, cam_in: &str) -> (String, Positions) {
    let cam = fx.get("cam").filter(|c| c.is_object()).cloned().unwrap_or_else(default_cam);
    let crop = cam_crop(&cam);
    if gs(fx, "layout") == "split" {
        const TOP: i64 = 1152; // 60 % juego, 40 % cámara
        const BOT: i64 = 1920 - TOP;
        let focus = fx.get("focus_x").and_then(num).unwrap_or(0.5);
        let fc = format!(
            "{main}scale=1080:{TOP}:force_original_aspect_ratio=increase,crop=1080:{TOP}:x='(iw-1080)*{focus:.3}':y=0,setsar=1[top];\
             {cam_in}{crop},scale=1080:{BOT}:force_original_aspect_ratio=increase,crop=1080:{BOT},setsar=1[bot];\
             [top][bot]vstack=inputs=2[stk];color=c=0xFFE844:s=1080x8[seam];[stk][seam]overlay=0:{}:shortest=1[v0]",
            TOP - 4
        );
        let pos = Positions {
            badge: "(W-w)/2:60".into(),
            caption: format!("(W-w)/2:{TOP}-h-40"),
            wm: ["48:1190", "W-w-48:220", "W-w-190:1190", "48:220"].map(String::from),
            wm_fixed: format!("W-w-36:{TOP}+30"),
            sub_y: "H-h-120".into(),
        };
        return (fc, pos);
    }
    let (cpw, cph) = ((gf(&cam, "w") * sw as f64).max(2.0), (gf(&cam, "h") * sh as f64).max(2.0));
    let (cam_w, border, cam_y) = (820i64, 8i64, 470i64);
    let mut cam_h = (cam_w as f64 * cph / cpw).clamp(360.0, 620.0) as i64;
    cam_h -= cam_h % 2;
    let mut game_h = 1080 * sh / sw.max(1);
    game_h -= game_h % 2;
    let game_y = (1920 - game_h - 160).min(cam_y + cam_h + border * 2 + 30);
    let fc = format!(
        "{main}split=2[mb][mf];[mb]scale=1080:1920:force_original_aspect_ratio=increase,crop=1080:1920,\
         boxblur=24:4,eq=brightness=-0.14,setsar=1[bg];[mf]scale=1080:{game_h},setsar=1[game];\
         {cam_in}{crop},scale={cam_w}:{cam_h}:force_original_aspect_ratio=increase,crop={cam_w}:{cam_h},\
         pad={}:{}:{border}:{border}:color=0xFFE844,setsar=1[camb];[bg][game]overlay=0:{game_y}[g1];[g1][camb]overlay=(W-w)/2:{cam_y}[v0]",
        cam_w + border * 2,
        cam_h + border * 2
    );
    let pos = Positions {
        badge: "(W-w)/2:60".into(),
        caption: "(W-w)/2:150".into(),
        wm: [format!("48:{game_y}+20"), "W-w-150:494".into(), format!("W-w-190:{game_y}+20"), "150:494".into()],
        wm_fixed: format!("W-w-36:{game_y}+20"),
        sub_y: "H-h-150".into(),
    };
    (fc, pos)
}

// --- Cámara del streamer ----------------------------------------------------------------

fn cams_path() -> PathBuf {
    logs().join("camaras_streamers.json")
}

pub fn load_cams() -> Value {
    read_json(&cams_path()).unwrap_or(json!({}))
}

pub fn load_cam(id: &str) -> Option<Value> {
    load_cams().get(id).filter(|c| c.is_object()).cloned()
}

/// Recuerda dónde está la cámara; lo puesto a mano pesa más que lo detectado.
pub fn save_cam(id: &str, cam: &Value, source: &str) {
    if id.is_empty() || !cam.is_object() {
        return;
    }
    let mut d = Some(load_cams()).filter(Value::is_object).unwrap_or(json!({}));
    if source == "auto" && d.get(id).is_some_and(|p| gs(p, "source") == "manual") {
        return;
    }
    d[id] = json!({"x": cam["x"], "y": cam["y"], "w": cam["w"], "h": cam["h"], "source": source});
    let _ = write_json(&cams_path(), &d);
}

type Face = (f64, f64, f64, f64);

/// Caras (centro x, centro y, ancho, alto) entre 0 y 1 en varios momentos.
pub fn faces(video: &Path, times: &[f64]) -> Vec<Face> {
    let (Ok(ff), true) = (ffmpeg(), haar::available()) else { return vec![] };
    let Ok(dir) = tempfile::tempdir() else { return vec![] };
    let mut out = vec![];
    for (i, t) in times.iter().enumerate() {
        let f = dir.path().join(format!("{i}.png"));
        let a = sv!["-y", "-v", "error", "-ss", format!("{t:.2}"), "-i", ps(video), "-frames:v", "1", ps(&f)];
        let _ = run_heavy(&ff, &a, 60);
        let Ok(img) = image::open(&f) else { continue };
        let mut g = gray(&img.to_rgb8());
        haar::equalize(&mut g);
        let (w, h) = (g.width() as f64, g.height() as f64);
        for (x, y, fw, fh) in haar::detect(&g, 1.1, 5, (g.width() / 60).max(24)) {
            out.push(((x as f64 + fw as f64 / 2.0) / w, (y as f64 + fh as f64 / 2.0) / h, fw as f64 / w, fh as f64 / h));
        }
    }
    out
}

pub fn gray(img: &image::RgbImage) -> image::GrayImage {
    image::GrayImage::from_fn(img.width(), img.height(), |x, y| {
        let [r, g, b] = img.get_pixel(x, y).0.map(u32::from);
        image::Luma([((r * 19595 + g * 38470 + b * 7471 + 0x8000) >> 16) as u8])
    })
}

/// Una cara pequeña que se repite en la misma zona es la webcam del streamer.
pub fn detect_cam(video: &Path, duration: f64) -> Option<Value> {
    let times: Vec<f64> = [0.1, 0.25, 0.4, 0.55, 0.7, 0.85].iter().map(|f| duration * f).collect();
    cam_from_faces(&faces(video, &times))
}

fn cam_from_faces(all: &[Face]) -> Option<Value> {
    let small: Vec<Face> = all.iter().copied().filter(|f| f.2 < 0.22).collect();
    let mut best: Vec<Face> = vec![];
    for c in &small {
        let g: Vec<Face> = small.iter().copied().filter(|f| (f.0 - c.0).abs() < 0.06 && (f.1 - c.1).abs() < 0.08).collect();
        if g.len() >= 3 && g.len() > best.len() {
            best = g;
        }
    }
    if best.is_empty() {
        return None;
    }
    let avg = |f: fn(&Face) -> f64| best.iter().map(f).sum::<f64>() / best.len() as f64;
    // Las webcams suelen ser 16:9 y unas 5 veces más anchas que la cara
    let w = (avg(|f| f.2) * 5.5).clamp(0.15, 0.45);
    let x = (avg(|f| f.0) - w / 2.0).max(0.0).min(1.0 - w);
    let y = (avg(|f| f.1) - w * 0.45).max(0.0).min(1.0 - w);
    Some(json!({"x": round(x, 4), "y": round(y, 4), "w": round(w, 4), "h": round(w, 4)}))
}

/// Zoom suave en los momentos con más energía; el más fuerte va a la cámara del streamer.
pub fn auto_zoom(raw: &Path, clip_duration: f64, cam: Option<&Value>, faces_only: bool, log: &Logger) -> Vec<Value> {
    let en = clipper::energy_profile(raw);
    if en.len() < 6 {
        return vec![];
    }
    let picks = zoom_picks(&en, clip_duration);
    let Some(strongest) = picks.first().copied() else { return vec![] };
    let mut order = picks;
    order.sort();
    let mut zooms = vec![];
    let mut names = vec![];
    for i in order {
        let t = round((i as f64 - 0.4).max(0.0), 2);
        if let Some(c) = cam.filter(|_| i == strongest) {
            let (x, y, w, h) = (gf(c, "x"), gf(c, "y"), gf(c, "w"), gf(c, "h"));
            let sc = round((0.85 / w.max(h)).clamp(1.6, 2.6), 2);
            zooms.push(json!({"t": t, "dur": 2.6, "x": round(x + w / 2.0, 4), "y": round(y + h / 2.0, 4), "scale": sc}));
            names.push(format!("{t:.1}s (cámara)"));
            continue;
        }
        let mut fc = faces(raw, &[i as f64]);
        if let Some(c) = cam {
            // Los demás zooms van al juego o la escena, no a la webcam
            let (x, y, w, h) = (gf(c, "x"), gf(c, "y"), gf(c, "w"), gf(c, "h"));
            fc.retain(|f| !(x <= f.0 && f.0 <= x + w && y <= f.1 && f.1 <= y + h));
        }
        if faces_only {
            fc.retain(|f| f.2 >= 0.08 && f.1 <= 0.65);
            if fc.is_empty() {
                continue;
            }
        }
        let (cx, cy) = fc.iter().max_by(|a, b| a.2.total_cmp(&b.2)).map_or((0.5, 0.42), |f| (f.0, f.1));
        zooms.push(json!({"t": t, "dur": 2.2, "x": round(cx, 4), "y": round(cy, 4), "scale": 1.5}));
        names.push(format!("{t:.1}s"));
    }
    if !zooms.is_empty() {
        log.log("editor", format!("Zoom automático en {}", names.join(", ")));
    }
    zooms
}

/// Hasta 3 segundos fuertes, separados 7 s; el primero es el más fuerte.
fn zoom_picks(en: &[f64], clip_duration: f64) -> Vec<usize> {
    let n = en.len() as f64;
    let dur = if clip_duration > 0.0 { clip_duration.min(n) } else { n };
    let avg = en.iter().sum::<f64>() / n;
    let mut cands: Vec<usize> = (0..en.len()).filter(|i| 2.5 <= *i as f64 && *i as f64 <= dur - 3.0).collect();
    cands.sort_by(|a, b| en[*b].total_cmp(&en[*a]).then(b.cmp(a)));
    let mut picks: Vec<usize> = vec![];
    for i in cands {
        if picks.len() >= 3 || (!picks.is_empty() && en[i] < avg * 1.25) {
            break;
        }
        if picks.iter().all(|p| p.abs_diff(i) >= 7) {
            picks.push(i);
        }
    }
    picks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normaliza_efectos() {
        let fx = normalize(
            &json!({"layout": "split", "zooms": [{"t": 5, "dur": 9}, {"t": 7, "scale": 9}, "x"], "marks": [{"type": "raro"}, {"t": 99, "color": "rojo"}]}),
            20.0,
        );
        assert_eq!(fx["cam"], default_cam());
        assert_eq!((gf(&fx["zooms"][0], "dur"), gf(&fx["zooms"][1], "scale")), (2.0, 3.0));
        assert_eq!(fx["marks"], json!([{"t": 20.0, "dur": 0.4, "type": "circle", "x": 0.5, "y": 0.5, "size": 0.22, "color": "#FFE844"}]));
        assert!(has_effects(&fx) && !has_effects(&normalize(&json!({}), 10.0)));
    }

    #[test]
    fn elige_picos_separados() {
        let mut e = vec![0.1; 30];
        (e[10], e[12], e[20]) = (0.9, 0.8, 0.7);
        assert_eq!(zoom_picks(&e, 30.0), [10, 20]);
    }

    #[test]
    fn camara_repetida() {
        let f = [(0.85, 0.15, 0.05, 0.09); 3];
        let c = cam_from_faces(&f).unwrap();
        assert_eq!((gf(&c, "w"), gf(&c, "x")), (0.275, 0.7125));
        assert!(cam_from_faces(&f[..2]).is_none());
    }
}
