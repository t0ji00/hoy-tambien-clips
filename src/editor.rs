//! Agente 4: edición vertical 9:16 (1080x1920) con marca, subtítulos, voz y portada.
use crate::clipper::{Clip, hook_style, probe_duration};
use crate::config::*;
use crate::draw::{self, Font, INK, WHITE, YELLOW};
use crate::util::*;
use crate::{copyright, effects, re, sv, voice, whisper};
use anyhow::{Result, bail};
use image::{Rgb, RgbImage, Rgba, RgbaImage, imageops, imageops::FilterType::{CatmullRom, Lanczos3}};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const LOUD: &str = "loudnorm=I=-14:TP=-1.5:LRA=11";
const X264: &str = "-c:v libx264 -preset veryfast -crf 22 -pix_fmt yuv420p";
const AAC: &str = "-c:a aac -b:a 128k";

fn flags(s: &str) -> impl Iterator<Item = String> + '_ {
    s.split(' ').map(String::from)
}

/// Ejecuta ffmpeg escribiendo en `out`; devuelve el final del error si falla.
fn ff(a: Vec<String>, out: &Path, secs: u64) -> Result<(), String> {
    let bin = ffmpeg().map_err(|e| e.to_string())?;
    let mut all = sv!["-y"];
    all.extend(a);
    all.push(ps(out));
    match run_heavy(&bin, &all, secs) {
        Ok(o) if o.ok && out.exists() => Ok(()),
        Ok(o) => Err(tail(&o.stderr, 300)),
        Err(e) => Err(e.to_string()),
    }
}

/// Procesa el video a un archivo aparte y solo lo reemplaza si salió bien.
fn ff_replace(a: Vec<String>, video: &Path, suffix: &str, secs: u64) -> Result<(), String> {
    let tmp = video.with_file_name(format!("{}{suffix}.mp4", stem(video)));
    let r = ff(a, &tmp, secs).and_then(|_| std::fs::rename(&tmp, video).map_err(|e| e.to_string()));
    if r.is_err() {
        rm(&tmp);
    }
    r
}

fn grab_frame(video: &Path, t: f64, quality: u32, out: &Path) -> bool {
    ff(sv!["-ss", format!("{t:.2}"), "-i", ps(video), "-frames:v", "1", "-q:v", quality], out, 60).is_ok()
}

// --- Tarjetas ---------------------------------------------------------------------

fn badge_png(text: &str, out: &Path) -> Result<()> {
    let f = Font::extra_bold()?;
    let (top, bottom) = f.ink(text, 34.0);
    let (w, h) = (f.width(text, 34.0).ceil() + 56.0, bottom - top + 32.0);
    let mut img = draw::blank(w as u32, h as u32);
    draw::round_rect(&mut img, (0.0, 0.0, w, h), 20.0, [12, 13, 16, 200]);
    draw::round_rect_outline(&mut img, (0.0, 0.0, w, h), 20.0, 2.0, [255, 255, 255, 90]);
    f.text(&mut img, 28.0, 16.0 - top, text, 34.0, WHITE);
    Ok(img.save(out)?)
}

/// Gancho superior: tarjeta amarilla de la marca con texto negro.
fn hook_png(text: &str, out: &Path) -> Result<()> {
    let upper = text.trim().to_uppercase();
    let words: Vec<&str> = upper.split_whitespace().collect();
    if words.is_empty() {
        bail!("sin texto");
    }
    let f = Font::black()?;
    let (pad_x, pad_y, sh) = (40.0, 26.0, 18.0);
    let (lines, size) = f.wrap(&words, 940.0 - pad_x * 2.0, 3, (62, 40, 4));
    let sz = size as f32;
    let (asc, desc) = f.metrics(sz);
    let line_h = asc + desc - (sz * 0.12).floor();
    let lines: Vec<String> = lines.iter().map(|l| draw::join(&words, l)).collect();
    let widths: Vec<f32> = lines.iter().map(|l| f.width(l, sz)).collect();
    let w = widths.iter().copied().fold(0.0, f32::max).floor() + pad_x * 2.0;
    let h = line_h * lines.len() as f32 + pad_y * 2.0;
    let (iw, ih) = ((w + sh * 2.0) as u32, (h + sh * 2.0) as u32);
    let mut shadow = draw::blank(iw, ih);
    draw::round_rect(&mut shadow, (sh, sh + 8.0, w, h), 30.0, [0, 0, 0, 150]);
    let mut img = draw::blur(&shadow, 10.0);
    draw::round_rect(&mut img, (sh, sh, w, h), 30.0, YELLOW);
    let mut y = sh + pad_y - (sz * 0.06).floor();
    for (l, lw) in lines.iter().zip(&widths) {
        f.text(&mut img, sh + (w - lw) / 2.0, y, l, sz, INK);
        y += line_h;
    }
    Ok(img.save(out)?)
}

fn watermark_png(text: &str, out: &Path) -> Result<()> {
    let f = Font::extra_bold()?;
    let (top, bottom) = f.ink(text, 40.0);
    let mut img = draw::blank((f.width(text, 40.0).ceil() + 24.0) as u32, (bottom - top + 24.0) as u32);
    f.text(&mut img, 14.0, 14.0 - top, text, 40.0, [0, 0, 0, 110]);
    f.text(&mut img, 12.0, 12.0 - top, text, 40.0, [255, 255, 255, 135]);
    Ok(img.save(out)?)
}

/// Segundos que la marca de agua pasa en cada sitio.
const WM_SECS: usize = 8;

/// La marca de agua se apaga, cambia de sitio y vuelve a aparecer, sin cruzar la imagen.
/// Devuelve el filtro que prepara la imagen y la posición para `overlay`.
fn moving_mark(i: usize, spots: &[String; 4]) -> (String, String) {
    let frames = WM_SECS * 30;
    let fade = format!(
        "[{i}:v]format=rgba,loop={}:1:0,setpts=N/30/TB,fade=in:0:10:alpha=1,fade=out:{}:10:alpha=1,loop=-1:{frames}:0,setpts=N/30/TB[wm]",
        frames - 1,
        frames - 10
    );
    let axis = |n: usize| {
        let v: Vec<&str> = spots.iter().map(|s| s.split(':').nth(n).unwrap_or("0")).collect();
        let k = format!("mod(floor(t/{WM_SECS}),4)");
        format!("if(eq({k},0),{},if(eq({k},1),{},if(eq({k},2),{},{})))", v[0], v[1], v[2], v[3])
    };
    (fade, format!("x='{}':y='{}':shortest=1", axis(0), axis(1)))
}

/// Logo de la campaña a opacidad completa sobre una placa oscura.
fn campaign_logo_png(logo: &Path, out: &Path) -> Result<()> {
    let src = image::open(logo)?;
    let mut lg = if src.width() > 360 || src.height() > 200 { src.resize(360, 200, Lanczos3) } else { src }.to_rgba8();
    let top = lg.pixels().map(|p| p.0[3]).max().filter(|m| *m > 0).unwrap_or(255) as f32;
    for p in lg.pixels_mut() {
        p.0[3] = (p.0[3] as f32 * 255.0 / top).round().min(255.0) as u8;
    }
    let (w, h) = (lg.width() + 52, lg.height() + 36);
    let mut plate = draw::blank(w, h);
    draw::round_rect(&mut plate, (0.0, 0.0, w as f32, h as f32), 22.0, [12, 12, 14, 205]);
    draw::over(&mut plate, &lg, 26, 18);
    Ok(plate.save(out)?)
}

// --- Subtítulos -------------------------------------------------------------------

type Sub = (f64, f64, String);

fn parse_srt(p: &Path) -> Vec<Sub> {
    let raw = read_lossy(p).unwrap_or_default();
    let mut out = vec![];
    for block in re!(r"\r?\n\r?\n").split(raw.trim()) {
        let lines: Vec<&str> = block.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        let Some((i, (a, b))) = lines.iter().take(2).enumerate().find_map(|(i, l)| Some((i, copyright::srt_times(l)?))) else {
            continue;
        };
        let text = lines[i + 1..].join(" ");
        if !text.is_empty() && b > a {
            out.push((a, b, text));
        }
    }
    out
}

/// Frases cortas estilo Reels, repartiendo el tiempo por letras.
fn split_subs(items: &[Sub]) -> Vec<Sub> {
    let mut out = vec![];
    for (start, end, text) in items {
        let mut chunks: Vec<String> = vec![];
        for w in text.split_whitespace() {
            match chunks.last_mut() {
                Some(c) if c.split(' ').count() < 4 && c.chars().count() + 1 + w.chars().count() <= 24 => {
                    c.push(' ');
                    c.push_str(w);
                }
                _ => chunks.push(w.into()),
            }
        }
        let total: usize = chunks.iter().map(|c| c.chars().count()).sum();
        let mut t = *start;
        for c in chunks {
            let d = (end - start) * c.chars().count() as f64 / total.max(1) as f64;
            out.push((t, t + d, c));
            t += d;
        }
    }
    out
}

/// Blanco con borde negro y la palabra clave en amarillo.
fn subtitle_png(text: &str, out: &Path) -> Result<()> {
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.is_empty() {
        bail!("sin texto");
    }
    let core = |w: &str| w.chars().filter(|c| c.is_alphanumeric() || *c == '_').count();
    let mut accent = 0;
    for i in 1..words.len() {
        if core(words[i]) > core(words[accent]) {
            accent = i;
        }
    }
    if core(words[accent]) < 4 {
        accent = usize::MAX;
    }
    let f = Font::extra_bold()?;
    let (lines, size) = f.wrap(&words, 960.0, 2, (76, 52, 6));
    let sz = size as f32;
    let space = f.width(" ", sz);
    let border = (size / 9).max(6) as f32;
    let (asc, desc) = f.metrics(sz);
    let step = asc + desc + (sz * 0.08).floor();
    let pad = border * 3.0;
    let widths: Vec<f32> =
        lines.iter().map(|l| l.iter().map(|i| f.width(words[*i], sz)).sum::<f32>() + space * (l.len() as f32 - 1.0)).collect();
    let w = widths.iter().copied().fold(0.0, f32::max).floor() + pad * 2.0;
    let h = step * lines.len() as f32 - (sz * 0.08).floor() + pad * 2.0;
    let mut layer = draw::blank(w as u32, h as u32 + 8);
    for (n, (line, lw)) in lines.iter().zip(&widths).enumerate() {
        let mut x = (w - lw) / 2.0;
        for i in line {
            f.text_stroke(&mut layer, x, pad + n as f32 * step, words[*i], sz, if *i == accent { YELLOW } else { WHITE }, border);
            x += f.width(words[*i], sz) + space;
        }
    }
    // La sombra es la misma silueta en negro
    let mut shadow = layer.clone();
    for p in shadow.pixels_mut() {
        p.0 = [0, 0, 0, p.0[3]];
    }
    let mut img = draw::blank(layer.width(), layer.height());
    draw::over(&mut img, &draw::blur(&shadow, border), 0, 6);
    draw::over(&mut img, &layer, 0, 0);
    Ok(img.save(out)?)
}

/// Entradas de ffmpeg y el número que le toca a cada una.
struct Inputs {
    a: Vec<String>,
    n: usize,
}

impl Inputs {
    fn new(p: &Path) -> Self {
        Self { a: sv!["-i", ps(p)], n: 1 }
    }
    fn add(&mut self, p: &Path) -> usize {
        self.a.extend(sv!["-i", ps(p)]);
        self.n += 1;
        self.n - 1
    }
}

/// Un letrero por frase, cada uno en su momento.
fn subtitle_chain(srt: &Path, y: &str, dir: &Path, inp: &mut Inputs, from: &str) -> Option<(Vec<String>, String)> {
    let mut subs = split_subs(&parse_srt(srt));
    subs.truncate(90); // tope para que el comando de ffmpeg siga siendo rápido
    if subs.is_empty() {
        return None;
    }
    let mut chains = vec![];
    let mut cur = from.to_string();
    for (n, (s, e, text)) in subs.iter().enumerate() {
        let png = dir.join(format!("sub_{:02}.png", n + 1));
        subtitle_png(text, &png).ok()?;
        let i = inp.add(&png);
        chains.push(format!("{cur}[{i}:v]overlay=(W-w)/2:{y}:enable='between(t,{s:.2},{e:.2})'[sv{i}]"));
        cur = format!("[sv{i}]");
    }
    Some((chains, cur))
}

fn burn_subtitles(video: &Path, srt: &Path, y: &str, log: &Logger) -> bool {
    let Ok(dir) = tempfile::tempdir() else { return false };
    let mut inp = Inputs::new(video);
    let Some((chains, cur)) = subtitle_chain(srt, y, dir.path(), &mut inp, "[0:v]") else { return false };
    let mut a = inp.a;
    a.extend(sv!["-filter_complex", chains.join(";"), "-map", cur, "-map", "0:a?"]);
    a.extend(flags(X264));
    a.extend(sv!["-c:a", "copy", "-movflags", "+faststart"]);
    ff_replace(a, video, "_subtmp", 300).map_err(|e| log.log("editor", format!("No se pudieron quemar los subtítulos: {e}"))).is_ok()
}

// --- Voz y cierre -----------------------------------------------------------------

fn intro_filter(audio: &str, voz: &str, d: f64) -> String {
    format!(
        "{audio}volume=enable='between(t,0,{:.2})':volume=0.22[orig];{voz}volume=1.35[voz];\
         [orig][voz]amix=inputs=2:duration=first:dropout_transition=0,{LOUD}",
        d + 0.35
    )
}

/// Pone la voz al inicio y baja mientras tanto el audio del directo.
fn mix_intro(video: &Path, mp3: &Path, log: &Logger) -> bool {
    let d = probe_duration(mp3);
    if d <= 0.3 {
        return false;
    }
    let fc = format!("{}[aout]", intro_filter("[0:a]", "[1:a]", d));
    let mut a = sv!["-i", ps(video), "-i", ps(mp3), "-filter_complex", fc, "-map", "0:v", "-map", "[aout]", "-c:v", "copy"];
    a.extend(flags(AAC));
    a.extend(sv!["-movflags", "+faststart"]);
    ff_replace(a, video, "_voztmp", 180).map_err(|e| log.log("editor", format!("No se pudo mezclar voz en off: {e}"))).is_ok()
}

const W: u32 = 1080;
const H: u32 = 1920;

fn outro_card(frame: &Path, out: &Path, channel: &str) -> Result<()> {
    let mut img = match image::open(frame) {
        Ok(f) => draw::blur(&imageops::resize(&f.to_rgba8(), W, H, Lanczos3), 10.0),
        Err(_) => RgbaImage::from_pixel(W, H, Rgba([10, 12, 16, 255])),
    };
    draw::over(&mut img, &outro_layer(channel)?, 0, 0);
    Ok(image::DynamicImage::ImageRgba8(img).to_rgb8().save(out)?)
}

/// El cierre sin fondo: oscurece lo que haya detrás y pone la tarjeta.
fn outro_layer(channel: &str) -> Result<RgbaImage> {
    let mut img = draw::blank(W, H);
    draw::over(&mut img, &RgbaImage::from_pixel(W, H, Rgba([6, 8, 12, 162])), 0, 0);
    // La tarjeta va en su propia capa para que se vea el fondo a través
    let rect = (100.0, 600.0, 880.0, 720.0);
    let mut card = draw::blank(W, H);
    draw::round_rect(&mut card, rect, 36.0, [13, 17, 26, 232]);
    draw::round_rect_outline(&mut card, rect, 36.0, 5.0, [255, 232, 68, 240]);
    draw::over(&mut img, &card, 0, 0);

    let f = Font::extra_bold()?;
    let center = |img: &mut RgbaImage, y: f32, t: &str, size: f32, c: draw::Color| {
        let (top, bottom) = f.ink(t, size);
        f.text(img, ((W as f32 - f.width(t, size)) / 2.0).floor(), y - top, t, size, c);
        y + bottom - top
    };
    let mut y = 652.0;
    if let Ok(logo) = image::open(ROOT.join("marca/logo_hoy_tambien.png")) {
        let ls = 136u32;
        let x = ((W - ls) / 2) as f32;
        draw::ellipse(&mut img, x - 5.0, y - 5.0, ls as f32 + 10.0, ls as f32 + 10.0, YELLOW);
        let mut lg = imageops::resize(&logo.to_rgba8(), ls, ls, Lanczos3);
        let mut mask = draw::blank(ls, ls);
        draw::ellipse(&mut mask, 0.0, 0.0, ls as f32, ls as f32, WHITE);
        for (p, m) in lg.pixels_mut().zip(mask.pixels()) {
            p.0[3] = (p.0[3] as u16 * m.0[3] as u16 / 255) as u8;
        }
        draw::over(&mut img, &lg, x as i64, y as i64);
        y += ls as f32 + 42.0;
    } else {
        y += 40.0;
    }
    y = center(&mut img, y, "¡SI TE GUSTÓ EL CLIP!", 52.0, YELLOW) + 30.0;
    y = center(&mut img, y, "DALE ME GUSTA", 48.0, WHITE) + 14.0;
    y = center(&mut img, y, "Y SÍGUENOS", 48.0, WHITE) + 44.0;

    let right = format!("+ SEGUIR · {}", channel.to_uppercase());
    let pills = [("ME GUSTA", YELLOW, [10, 12, 16, 255]), (right.as_str(), [59, 130, 246, 255], WHITE)];
    let widths = pills.map(|p| f.width(p.0, 30.0).ceil() + 56.0);
    let (ph, gap) = (76.0, 24.0);
    let mut x = ((W as f32 - widths[0] - widths[1] - gap) / 2.0).floor();
    for ((t, bg, fg), w) in pills.iter().zip(widths) {
        draw::round_rect(&mut img, (x, y, w, ph), 38.0, *bg);
        let (top, bottom) = f.ink(t, 30.0);
        f.text(&mut img, x + 28.0, y + ((ph - (bottom - top)) / 2.0).floor() - top, t, 30.0, *fg);
        x += w + gap;
    }
    center(&mut img, y + ph + 44.0, "CLIPS NUEVOS TODOS LOS DÍAS", 26.0, [168, 180, 198, 255]);
    Ok(img)
}

/// El audio de cierre se guarda para no gastar créditos en cada clip.
fn outro_audio(s: &Settings, log: &Logger) -> Option<PathBuf> {
    let text = s.outro_cta_text.trim();
    if !s.enable_voiceover || text.is_empty() {
        return None;
    }
    let cached = logs().join(format!("outro_cta_{}_{}.mp3", voice::provider(), &crate::downloader::sha10(text)[..8]));
    let ready = std::fs::metadata(&cached).is_ok_and(|m| m.len() > 1024);
    (ready || voice::synthesize(text, &cached, &s.voice_name, log)).then_some(cached)
}

fn outro_secs(mp3: Option<&Path>) -> f64 {
    mp3.map_or(2.6, |m| (probe_duration(m) + 0.35).max(2.4))
}

fn append_outro(video: &Path, s: &Settings, log: &Logger) -> bool {
    let total = probe_duration(video);
    let Ok(dir) = tempfile::tempdir() else { return false };
    if total < 5.0 {
        return false;
    }
    let (frame, card, seg) = (dir.path().join("frame.jpg"), dir.path().join("card.png"), dir.path().join("seg.mp4"));
    grab_frame(video, (total - 0.3).max(0.1), 2, &frame);
    if let Err(e) = outro_card(&frame, &card, &s.channel_name) {
        log.log("editor", format!("No se pudo dibujar el cierre: {e}"));
        return false;
    }
    let mp3 = outro_audio(s, log);
    let dur = outro_secs(mp3.as_deref());
    let mut a = sv!["-loop", "1", "-t", format!("{dur:.2}"), "-i", ps(&card)];
    match &mp3 {
        Some(m) => a.extend(sv![
            "-i", ps(m), "-af",
            format!("apad,atrim=0:{dur:.2},aresample=44100,aformat=channel_layouts=stereo,{LOUD}")
        ]),
        None => a.extend(sv!["-f", "lavfi", "-t", format!("{dur:.2}"), "-i", "anullsrc=r=44100:cl=stereo"]),
    }
    a.extend(sv!["-vf", "fps=30,scale=1080:1920,setsar=1,format=yuv420p"]);
    a.extend(flags(X264).chain(flags(AAC)));
    a.push("-shortest".into());
    if let Err(e) = ff(a, &seg, 120) {
        log.log("editor", format!("No se pudo crear cierre CTA: {e}"));
        return false;
    }
    let v = "fps=30,scale=1080:1920,setsar=1,setpts=PTS-STARTPTS";
    let au = "aresample=44100,aformat=channel_layouts=stereo,asetpts=PTS-STARTPTS";
    let fc = format!("[0:v]{v}[v1];[1:v]{v}[v2];[0:a]{au}[a1];[1:a]{au}[a2];[v1][a1][v2][a2]concat=n=2:v=1:a=1[vout][aout]");
    let mut a = sv!["-i", ps(video), "-i", ps(&seg), "-filter_complex", fc, "-map", "[vout]", "-map", "[aout]"];
    a.extend(flags(X264).chain(flags(AAC)));
    a.extend(sv!["-movflags", "+faststart"]);
    if let Err(e) = ff_replace(a, video, "_outrotmp", 300) {
        log.log("editor", format!("No se pudo agregar cierre CTA: {e}"));
        return false;
    }
    log.log("editor", format!("Pausa final CTA agregada en {} (+{dur:.1} s)", fname(video)));
    true
}

// --- Portada ------------------------------------------------------------------------

const STOPWORDS: &str = " de del la las el los en y a un una unos unas que con por para al se su sus lo le les es fue \
    sobre como más mas muy esto esta este eso esa ese ";

/// De 2 a 4 palabras de impacto para la miniatura.
fn cover_headline(title: &str) -> String {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let words: Vec<&str> = title
        .split_whitespace()
        .map(|w| w.trim_start_matches(|c| !word(c)).trim_end_matches(|c| !word(c) && c != '!' && c != '?'))
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() <= 4 {
        return words.join(" ").to_uppercase();
    }
    let strong: Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| !STOPWORDS.contains(&format!(" {} ", w.to_lowercase().trim_matches(['!', '?']))))
        .collect();
    let pick = if strong.len() >= 2 { &strong } else { &words };
    pick[..pick.len().min(3)].join(" ").to_uppercase()
}

fn stats(v: impl Iterator<Item = f64> + Clone) -> (f64, f64) {
    let n = v.clone().count().max(1) as f64;
    let mean = v.clone().sum::<f64>() / n;
    (mean, (v.map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt())
}

/// Nitidez, contraste y color de la zona central; castiga cuadros oscuros o quemados.
fn frame_score(img: &RgbImage) -> f64 {
    let small = imageops::resize(img, 216, 384, CatmullRom);
    let crop = imageops::crop_imm(&small, 16, 40, 184, 280).to_image();
    let g = effects::gray(&crop);
    let (w, h) = g.dimensions();
    let px = |x: u32, y: u32| g.get_pixel(x, y).0[0] as i32;
    let mut edges = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let v = px(x, y);
            edges.push(if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
                v
            } else {
                let sum: i32 = (y - 1..=y + 1).flat_map(|b| (x - 1..=x + 1).map(move |a| (a, b))).map(|(a, b)| px(a, b)).sum();
                (9 * v - sum).clamp(0, 255)
            } as f64);
        }
    }
    let sharp = stats(edges.iter().copied()).1;
    let (bright, contrast) = stats(g.pixels().map(|p| p.0[0] as f64));
    let sat = stats(crop.pixels().map(|p| {
        let (hi, lo) = (p.0.iter().max().copied().unwrap_or(0) as f64, p.0.iter().min().copied().unwrap_or(0) as f64);
        if hi > 0.0 { (255.0 * (hi - lo) / hi).floor() } else { 0.0 }
    }))
    .0;
    let penalty = (62.0 - bright).max(0.0) * 0.9 + (bright - 205.0).max(0.0) * 1.1;
    sharp * 1.5 + contrast * 0.75 + sat * 0.25 - penalty
}

/// Un poco más de contraste, color y nitidez.
fn enhance(img: &mut RgbImage) {
    let mix = |base: f32, v: f32, k: f32| (base + (v - base) * k).clamp(0.0, 255.0);
    let mean = (stats(effects::gray(img).pixels().map(|p| p.0[0] as f64)).0 + 0.5).floor() as f32;
    for p in img.pixels_mut() {
        let c = p.0.map(|v| mix(mean, v as f32, 1.12).floor());
        let l = (c[0] * 0.299 + c[1] * 0.587 + c[2] * 0.114).round();
        p.0 = c.map(|v| mix(l, v, 1.10) as u8);
    }
    let src = img.clone();
    let (w, h) = src.dimensions();
    for y in 1..h.saturating_sub(1) {
        for x in 1..w.saturating_sub(1) {
            let mut sum = [0u32; 3];
            for b in y - 1..=y + 1 {
                for a in x - 1..=x + 1 {
                    let k = if a == x && b == y { 5 } else { 1 };
                    for (s, v) in sum.iter_mut().zip(src.get_pixel(a, b).0) {
                        *s += v as u32 * k;
                    }
                }
            }
            let o = src.get_pixel(x, y).0;
            img.put_pixel(x, y, Rgb(std::array::from_fn(|i| mix((sum[i] as f32 / 13.0).round(), o[i] as f32, 1.15) as u8)));
        }
    }
}

fn paint_cover(frame: RgbImage, title: &str, out: &Path) -> Result<()> {
    let mut frame = frame;
    enhance(&mut frame);
    let (w, h) = frame.dimensions();
    let mut img = image::DynamicImage::ImageRgb8(frame).to_rgba8();
    // Degradado en el tercio inferior para que el texto destaque
    let y0 = (h as f32 * 0.62) as u32;
    let mut grad = draw::blank(w, h);
    for y in y0..h {
        let a = (185.0 * (y - y0) as f32 / (h - y0).max(1) as f32) as u8;
        for x in 0..w {
            grad.put_pixel(x, y, Rgba([6, 8, 12, a]));
        }
    }
    draw::over(&mut img, &grad, 0, 0);
    let head = cover_headline(title);
    let words: Vec<&str> = head.split_whitespace().collect();
    if !words.is_empty() {
        let f = Font::black()?;
        let (lines, size) = f.wrap(&words, (w as f32 * 0.88).floor(), 2, (((w as f32 * 0.105) as i32).max(56), 44, 6));
        let sz = size as f32;
        let (asc, desc) = f.metrics(sz);
        let line_h = asc + desc - (sz * 0.1).floor();
        let mut y = h as f32 - line_h * lines.len() as f32 - (h as f32 * 0.085).floor();
        for l in &lines {
            let t = draw::join(&words, l);
            f.text_stroke(&mut img, (w as f32 - f.width(&t, sz)) / 2.0, y, &t, sz, YELLOW, (size / 10).max(6) as f32);
            y += line_h;
        }
    }
    let mut buf = vec![];
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 92)
        .encode_image(&image::DynamicImage::ImageRgba8(img).to_rgb8())?;
    write_atomic(out, &buf)
}

/// Portada con el cuadro más nítido y expresivo y un titular corto.
pub fn expressive_cover(video: &Path, title: &str, cover: &Path, log: &Logger) -> bool {
    if !video.exists() {
        return false;
    }
    let d = Some(probe_duration(video)).filter(|d| *d > 0.0).unwrap_or(10.0);
    if let Some(p) = cover.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let Ok(dir) = tempfile::tempdir() else { return false };
    // Entre 12 % y 70 % para no caer en la pantalla de cierre
    let times = [0.12, 0.24, 0.36, 0.48, 0.60, 0.70].map(|r| round((d * r).min(d - 0.5).max(0.2), 2));
    let mut best: Option<(f64, RgbImage)> = None;
    for (i, t) in times.iter().enumerate() {
        if i > 0 && times[i - 1] == *t {
            continue;
        }
        let f = dir.path().join(format!("f_{i}.jpg"));
        if !grab_frame(video, *t, 3, &f) {
            continue;
        }
        let Ok(img) = image::open(&f).map(|i| i.to_rgb8()) else { continue };
        let sc = frame_score(&img);
        if best.as_ref().is_none_or(|b| sc > b.0) {
            best = Some((sc, img));
        }
    }
    if let Some((_, img)) = best {
        match paint_cover(img, title, cover) {
            Ok(()) => return true,
            Err(e) => log.log("editor", format!("Portada simple, sin titular: {e}")),
        }
    }
    grab_frame(video, times[0], 2, cover)
}

// --- Clip completo --------------------------------------------------------------------

/// Zoom automático cuando el clip no trae efectos marcados a mano.
fn auto_effects(fx: &mut Value, meta: &Value, raw: &Path, dur: f64, log: &Logger) {
    let id = gs(meta, "streamer_id");
    // En campañas y podcasts no hay webcam: el zoom va solo a caras reales
    let podcast = gb(meta, "campaign") || load_streamers().iter().any(|s| gs(s, "id") == id && gb(s, "sin_webcam"));
    let mut cam = if podcast { None } else { effects::load_cam(&id) };
    if cam.is_none() && !podcast {
        cam = effects::detect_cam(raw, dur);
        if let Some(c) = &cam {
            effects::save_cam(&id, c, "auto");
            log.log("editor", format!("Cámara del streamer detectada en {c}"));
        }
    }
    fx["zooms"] = json!(effects::auto_zoom(raw, dur, cam.as_ref(), podcast, log));
    if let Some(c) = cam.filter(|_| !gb(fx, "cam")) {
        fx["cam"] = c;
    }
}

/// Imágenes fijas que van sobre el clip.
struct Art<'a> {
    badge: Option<&'a Path>,
    wm: Option<&'a Path>,
    cap: Option<&'a Path>,
    crop: bool,
    /// La marca de agua propia cambia de sitio; el logo de una campaña se queda quieto.
    moving: bool,
}

/// Formato vertical con marca y titular. Devuelve los filtros, la etiqueta final y la altura de los subtítulos.
fn compose(raw: &Path, fx: &Value, art: &Art, inp: &mut Inputs, main: &str) -> (String, String, String) {
    let mut add = |p: Option<&Path>| p.map(|p| inp.add(p));
    let (badge, wm, cap) = (add(art.badge), add(art.wm), add(art.cap));
    let mut sub_y = "H-h-300".to_string();
    // Lejos del titular (arriba), los subtítulos (abajo) y los botones de las apps (derecha, desde la mitad)
    let mut spots = ["48:1160", "W-w-48:680", "(W-w)/2:1310", "48:680"].map(String::from);
    let mut low = "W-w-36:(H/2)+200".to_string();
    let top = "(W-w)/2:105".to_string();
    let (mut fc, layers) = if gs(fx, "layout") != "normal" {
        let cam_i = inp.add(raw);
        let (f, pos) = effects::layout_filter(fx, effects::probe_dims(raw), main, &format!("[{cam_i}:v]"));
        sub_y = pos.sub_y;
        low = pos.wm_fixed;
        spots = pos.wm;
        (f, vec![(badge, pos.badge), (cap, pos.caption), (wm, low)])
    } else if art.crop {
        let f = format!("{main}scale=1080:1920:force_original_aspect_ratio=increase,crop=1080:1920[v0]");
        (f, vec![(badge, top), (wm, low)])
    } else {
        let f = format!(
            "{main}split=2[ma][mb];[ma]scale=1080:1920:force_original_aspect_ratio=increase,crop=1080:1920,\
             boxblur=24:4,eq=brightness=-0.12[bg];\
             [mb]scale=1080:-2:force_original_aspect_ratio=decrease[fg];[bg][fg]overlay=(W-w)/2:(H-h)/2[v0]"
        );
        (f, vec![(badge, top), (cap, "x='(W-w)/2':y='max(190,640-h)'".into()), (wm, low)])
    };
    let mut cur = "[v0]".to_string();
    for (i, pos) in layers {
        if let Some(i) = i {
            if art.moving && Some(i) == wm {
                let (fade, xy) = moving_mark(i, &spots);
                fc += &format!(";{fade};{cur}[wm]overlay={xy}[l{i}]");
                cur = format!("[l{i}]");
                continue;
            }
            fc += &format!(";{cur}[{i}:v]overlay={pos}[l{i}]");
            cur = format!("[l{i}]");
        }
    }
    (fc, cur, sub_y)
}

/// Zoom, marca, subtítulos, voz y cierre en una sola codificación.
#[allow(clippy::too_many_arguments)]
fn one_pass(
    raw: &Path, out: &Path, fx: &Value, art: &Art, srt: Option<&Path>, voz: Option<&Path>, outro: bool, s: &Settings, log: &Logger,
) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let total = probe_duration(raw);
    if total < 1.0 {
        bail!("corte ilegible");
    }
    let mut inp = Inputs::new(raw);
    let mut fc: Vec<String> = vec![];
    let mut main = "[0:v]".to_string();
    if let Some((extra, chains, cur)) = effects::filters(raw, fx, dir.path(), inp.n) {
        inp.n += extra.iter().filter(|x| *x == "-i").count();
        inp.a.extend(extra);
        fc.extend(chains);
        main = cur;
    }
    let (f, mut cur, sub_y) = compose(raw, fx, art, &mut inp, &main);
    fc.push(f);
    if let Some((chains, c)) = srt.and_then(|p| subtitle_chain(p, &sub_y, dir.path(), &mut inp, &cur)) {
        fc.extend(chains);
        cur = c;
    }

    // Mismo tratamiento de audio que paso a paso
    let same = "aresample=44100,aformat=channel_layouts=stereo,asetpts=PTS-STARTPTS";
    let mut audio = format!("[0:a]{LOUD}");
    if let Some((v, d)) = voz.map(|v| (v, probe_duration(v))).filter(|x| x.1 > 0.3) {
        let i = inp.add(v);
        audio = format!("{audio}[a0];{}", intro_filter("[a0]", &format!("[{i}:a]"), d));
    }
    fc.push(format!("{audio},{same}[a1]"));

    let mut want = total;
    // Igual que antes, los clips de menos de 5 s van sin cierre
    if outro && total >= 5.0 {
        let mp3 = outro_audio(s, log);
        let dur = outro_secs(mp3.as_deref());
        want += dur;
        let card = dir.path().join("cierre.png");
        outro_layer(&s.channel_name)?.save(&card)?;
        let c = inp.add(&card);
        // zoompan no avisa bien de su final y fps seguiría repitiendo el último cuadro: se cuenta cuántos tocan
        let frames = (total * 30.0).round() as i64;
        fc.push(format!("{cur}fps=30,trim=end_frame={frames},setsar=1,format=yuv420p,setpts=PTS-STARTPTS,split=2[v1][last]"));
        let n = (dur * 30.0).round() as i64;
        // El fondo del cierre es el último cuadro, desenfocado y quieto
        fc.push(format!(
            "[last]trim=start={:.2},trim=end_frame=1,gblur=sigma=10,loop=loop={}:size=1:start=0,setpts=N/30/TB[lb];\
             [lb][{c}:v]overlay=0:0,trim=end_frame={n},setsar=1,format=yuv420p[v2]",
            (total - 0.3).max(0.1),
            n - 1
        ));
        let tail = format!("apad,atrim=0:{dur:.2},aresample=44100,aformat=channel_layouts=stereo,{LOUD},{same}[a2]");
        match &mp3 {
            Some(m) => {
                let i = inp.add(m);
                fc.push(format!("[{i}:a]{tail}"));
            }
            None => fc.push(format!("anullsrc=r=44100:cl=stereo:d={dur:.2},{same}[a2]")),
        }
        fc.push("[v1][a1][v2][a2]concat=n=2:v=1:a=1[vout][aout]".into());
    } else {
        fc.push(format!("{cur}null[vout];[a1]anull[aout]"));
    }

    let tmp = out.with_file_name(format!("{}_pasada.mp4", stem(out)));
    let mut a = inp.a;
    a.extend(sv!["-filter_complex", fc.join(";"), "-map", "[vout]", "-map", "[aout]"]);
    a.extend(flags(X264).chain(flags(AAC)));
    a.extend(sv!["-movflags", "+faststart"]);
    let r = ff(a, &tmp, 600).map_err(anyhow::Error::msg).and_then(|_| {
        let got = probe_duration(&tmp);
        if (got - want).abs() > 1.0 {
            bail!("duró {got:.1} s y debía durar {want:.1} s");
        }
        Ok(std::fs::rename(&tmp, out)?)
    });
    if r.is_err() {
        rm(&tmp);
    }
    r
}

/// Crea el MP4, la portada y los datos del clip.
pub fn render_clip(source: &Path, clip: &Clip, out_dir: &Path, meta: &Value, s: &Settings, log: &Logger) -> Result<Value> {
    ffmpeg()?;
    std::fs::create_dir_all(out_dir)?;
    let name = format!("clip_{:02}", clip.index);
    let file = |suffix: &str| out_dir.join(format!("{name}{suffix}"));
    let (raw, fx_cut, final_mp4) = (file("_raw.mp4"), file("_fx.mp4"), file(".mp4"));
    let (badge, wm, cap) = (file("_badge.png"), file("_wm.png"), file("_cap.png"));
    let (cover, srt) = (file("_portada.jpg"), file(".srt"));
    let _clean = Cleanup(vec![raw.clone(), fx_cut.clone(), badge.clone(), wm.clone(), cap.clone()]);

    let campaign = gb(meta, "campaign");
    let outro = s.enable_outro_cta && !campaign;
    let mut a = sv!["-ss", format!("{:.2}", clip.start), "-i", ps(source), "-t", format!("{:.2}", clip.duration)];
    // El clip con cierre siempre sale a 30 cuadros: editar los demás es trabajo perdido
    if saving() && outro && effects::probe_fps(source) > 30.5 {
        a.extend(sv!["-vf", "fps=30"]);
    }
    a.extend(flags("-c:v libx264 -preset veryfast -crf 22").chain(flags(AAC)));
    if let Err(e) = ff(a, &raw, 240) {
        bail!("Error cortando clip {}: {e}", clip.index);
    }
    let has_srt = match &clip.segs {
        Some(g) if s.auto_subtitles => !g.is_empty() && write_atomic(&srt, whisper::to_srt(g).as_bytes()).is_ok(),
        _ => whisper::clip_srt(&raw, &srt, s, log),
    };

    let given = meta.get("effects").cloned().unwrap_or(Value::Null);
    let mut fx = effects::normalize(&given, clip.duration);
    if !truthy(Some(&given)) && env_not_off("AUTO_ZOOM") {
        auto_effects(&mut fx, meta, &raw, clip.duration, log);
    }

    // En campañas el clip es de la marca: sin nada de Hoy También
    let brand = format!("{}  |  {}", s.watermark_text, gsd(meta, "handle", "@streamer"));
    let has_wm = if campaign {
        let logo = PathBuf::from(gs(&meta["campaign"], "logo"));
        logo.is_file()
            && campaign_logo_png(&logo, &wm)
                .map_err(|e| log.log("editor", format!("No se pudo preparar el logo de la campaña: {e}")))
                .is_ok()
    } else {
        watermark_png(&s.watermark_text, &wm).is_ok()
    };
    let art = Art {
        badge: (!campaign && badge_png(&brand, &badge).is_ok()).then_some(badge.as_path()),
        wm: has_wm.then_some(wm.as_path()),
        cap: hook_png(&clip.title, &cap).is_ok().then_some(cap.as_path()),
        crop: s.clip_layout == "crop",
        moving: !campaign,
    };
    let subs = has_srt.then_some(srt.as_path());

    let intro = if clip.intro_voice.is_empty() { &clip.title } else { &clip.intro_voice }.trim().to_string();
    let mp3 = file("_voz.mp3");
    let voiced = || s.enable_voiceover && !intro.is_empty() && !campaign && voice::synthesize(&intro, &mp3, &s.voice_name, log);
    let mut ready = None;
    let mut done = false;
    if saving() {
        let v = voiced();
        ready = Some(v);
        match one_pass(&raw, &final_mp4, &fx, &art, subs, v.then_some(mp3.as_path()), outro, s, log) {
            Ok(()) => {
                done = true;
                log.log("editor", format!("Clip armado en una pasada: {name}.mp4"));
            }
            Err(e) => log.log("editor", format!("No se pudo armar en una pasada, sigo paso a paso: {e}")),
        }
    }
    if !done {
        let main_src = if effects::apply(&raw, &fx_cut, &fx, log) { &fx_cut } else { &raw };
        let mut inp = Inputs::new(main_src);
        let (mut fc, cur, sub_y) = compose(&raw, &fx, &art, &mut inp, "[0:v]");
        fc += &format!(";{cur}null[vout]");
        let mut a = inp.a;
        a.extend(sv!["-filter_complex", fc, "-map", "[vout]", "-map", "0:a?", "-af", LOUD]);
        a.extend(flags(X264).chain(flags(AAC)));
        a.extend(sv!["-movflags", "+faststart"]);
        if let Err(e) = ff(a, &final_mp4, 300) {
            rm(&mp3);
            bail!("Error renderizando clip {}: {e}", clip.index);
        }
        if has_srt && burn_subtitles(&final_mp4, &srt, &sub_y, log) {
            log.log("editor", format!("Subtítulos quemados en {name}.mp4 ({})", fname(&srt)));
        }
        if ready.unwrap_or_else(voiced) && mix_intro(&final_mp4, &mp3, log) {
            log.log("editor", format!("Voz en off agregada en {name}.mp4 ({})", s.voice_name));
        }
        if outro {
            append_outro(&final_mp4, s, log);
        }
    }
    rm(&mp3);
    let final_dur = Some(probe_duration(&final_mp4)).filter(|d| *d > 0.0).unwrap_or(clip.duration);
    expressive_cover(&final_mp4, &clip.title, &cover, log);

    let risk = copyright::analyze(&final_mp4, has_srt.then_some(srt.as_path()));
    if ["medio", "alto"].contains(&gs(&risk, "risk").as_str()) {
        log.log("editor", format!("Alerta audio ({}, {}/100): {}", gs(&risk, "risk"), gs(&risk, "score"), gs(&risk, "reason")));
    }
    let style = if clip.hook_style.is_empty() { hook_style(&clip.title) } else { &clip.hook_style };
    let id = gs(meta, "id");
    let existing = |p: &Path| if p.exists() { ps(p) } else { String::new() };
    let record = json!({
        "clip_id": format!("{id}_{name}"),
        "stream_id": id,
        "streamer_id": gs(meta, "streamer_id"),
        "streamer_name": gs(meta, "streamer_name"),
        "handle": gs(meta, "handle"),
        "source_title": gs(meta, "title"),
        "source_url": gs(meta, "url"),
        "title": clip.title,
        "hook_style": style,
        "debate_question": clip.debate_question,
        "intro_voice": intro,
        "description": clip.description,
        "hashtags": clip.hashtags,
        "start": clip.start,
        "end": clip.end,
        "duration": round(final_dur, 2),
        "score": clip.score,
        "copyright_check": risk,
        "video_path": ps(&final_mp4),
        "cover_path": existing(&cover),
        "srt_path": existing(&srt),
        "effects": if effects::has_effects(&fx) { fx } else { json!({}) },
        "campaign": meta.get("campaign").filter(|c| truthy(Some(c))),
        "platforms": s.publish_platforms,
        "solo_volumen": clip.by_volume,
        "status": "pendiente_revision",
    });
    write_json(&file(".json"), &record)?;
    log.log("editor", format!("Exportado {name}.mp4 ({:.0} s, puntaje {:.1}/10)", clip.duration, clip.score));
    Ok(record)
}

/// Borra los archivos intermedios también cuando algo falla.
struct Cleanup(Vec<PathBuf>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        self.0.iter().for_each(|p| rm(p));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titular_de_portada() {
        assert_eq!(cover_headline("¡Nadie lo vio!"), "NADIE LO VIO!");
        assert_eq!(cover_headline("La reacción de Ibai lo dice todo"), "REACCIÓN IBAI DICE");
    }

    #[test]
    fn parte_subtitulos() {
        let s = split_subs(&[(0.0, 10.0, "uno dos tres cuatro cinco".into())]);
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].2.as_str(), s[1].2.as_str(), s[1].1), ("uno dos tres cuatro", "cinco", 10.0));
    }

    /// Mismo clip con el modo anterior y con el de ahorro, para compararlos. Se corre a mano:
    /// PRUEBA_VIDEO=... PRUEBA_INICIO=79 PRUEBA_FIN=126 MODO_AHORRO=0|1 cargo test --release comparar -- --ignored --nocapture
    #[test]
    #[ignore]
    fn comparar() {
        load_env();
        let get = |k: &str| std::env::var(k).unwrap();
        let (video, start, end) = (PathBuf::from(get("PRUEBA_VIDEO")), get("PRUEBA_INICIO"), get("PRUEBA_FIN"));
        let (start, end): (f64, f64) = (start.parse().unwrap(), end.parse().unwrap());
        let title = "Nadie esperaba lo que pasó aquí".to_string();
        let mut clip = Clip { index: 1, start, end, duration: end - start, score: 9.0, title, ..Default::default() };
        // Texto ya escuchado, como lo deja la elección de momentos
        if let Ok(j) = std::env::var("PRUEBA_TEXTO") {
            let v = read_json(Path::new(&j)).unwrap();
            let g = arr(&v, "segments").iter();
            let off: f64 = get("PRUEBA_DESDE").parse().unwrap(); // dónde empieza el tramo escuchado
            let g: Vec<_> =
                g.map(|x| whisper::Seg { start: gf(x, "start") + off, end: gf(x, "end") + off, text: gs(x, "text") }).collect();
            clip.segs = crate::clipper::reuse(&g, &[(off, end + 4.0)], start, end);
        }
        let out = output().join(if saving() { "prueba_ahorro" } else { "prueba_antes" });
        let mut meta = json!({"id": "prueba", "streamer_id": "prueba", "streamer_name": "Prueba", "handle": "@prueba"});
        // Otro formato: PRUEBA_FORMATO=split
        if let Ok(l) = std::env::var("PRUEBA_FORMATO") {
            meta["effects"] = json!({ "layout": l });
        }
        HEAVY_LOW.store(low_power(), std::sync::atomic::Ordering::Relaxed);
        let t = std::time::Instant::now();
        let log = Logger::new(logs().join("prueba.log"));
        render_clip(&video, &clip, &out, &meta, &Settings::load(), &log).unwrap();
        println!("{} en {:.1} s", out.display(), t.elapsed().as_secs_f64());
    }
}
