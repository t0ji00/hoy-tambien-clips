//! Agente 3: encuentra los mejores momentos con audio, transcripción e IA.
use crate::config::*;
use crate::util::*;
use crate::whisper::{self, Seg};
use crate::{llm, re, sv};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::path::Path;

pub const HOOK_STYLES: [(&str, &str); 5] = [
    ("pregunta", "Pregunta"),
    ("polemica", "Polémica"),
    ("reaccion", "Reacción"),
    ("dato_impacto", "Dato / Impacto"),
    ("intriga", "Intriga"),
];

/// Clasifica un titular en uno de los 5 estilos de gancho.
pub fn hook_style(title: &str) -> &'static str {
    let low = title.trim().to_lowercase();
    if low.contains(['?', '¿'])
        || re!(r"^(por qué|porque|cómo|como|qué|que|quién|quien|cuál|cual)\b").is_match(&low)
    {
        "pregunta"
    } else if re!(r"\b(polémic|polemic|tenso|pelea|discus|critica|se fue contra|le dijo|explot|fuerte|sin filtro|humill|trol|beef)\b")
        .is_match(&low)
    {
        "polemica"
    } else if re!(r"\b(reacci[oó]n|no pudo creer|qued[oó] en shock|cara de|mira c[oó]mo|no lo creyeron|enloqueci|se rio|llor[oó])\b")
        .is_match(&low)
    {
        "reaccion"
    } else if re!(r"(\d+\s*(seg|min|mil|m|k|%|d[oó]lares|euros|años|veces)|r[eé]cord|millones|primera vez|nunca antes)").is_match(&low) {
        "dato_impacto"
    } else {
        "intriga"
    }
}

fn debate_question(style: &str, streamer: &str) -> String {
    match style {
        "pregunta" => format!("¿Tú qué habrías hecho en el lugar de {streamer}?"),
        "polemica" => "¿Quién tuvo la razón aquí? Te leo en los comentarios.".into(),
        "reaccion" => "¿Exageró o era la única reacción posible?".into(),
        "dato_impacto" => "¿Te esperabas esa cifra o te sorprendió?".into(),
        _ => "¿Qué opinas de cómo terminó este momento?".into(),
    }
}

#[derive(Clone, Debug, Default)]
pub struct Clip {
    pub index: usize,
    pub start: f64,
    pub end: f64,
    pub duration: f64,
    pub score: f64,
    pub title: String,
    pub description: String,
    pub hashtags: Vec<String>,
    pub intro_voice: String,
    pub hook_style: String,
    pub debate_question: String,
    /// Lo que ya se transcribió de este tramo, contado desde el inicio del clip.
    pub segs: Option<Vec<Seg>>,
    /// Elegido solo por volumen porque falló la transcripción o la IA: no se publica sin revisarlo.
    pub by_volume: bool,
}

pub fn probe_duration(p: &Path) -> f64 {
    let Some(bin) = find_bin("ffprobe") else { return 0.0 };
    let a = sv!["-v", "error", "-show_entries", "format=duration", "-of", "default=noprint_wrappers=1:nokey=1", ps(p)];
    match run(&mut args(&bin, &a), None, 30) {
        Ok(o) if o.ok => o.text().trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Audio mono de 16 bits.
pub fn pcm(p: &Path, rate: u32, max_secs: Option<u32>, timeout: u64) -> Result<Vec<i16>> {
    let mut a = sv!["-v", "error", "-i", ps(p)];
    if let Some(t) = max_secs {
        a.extend(sv!["-t", t]);
    }
    a.extend(sv!["-vn", "-ac", "1", "-ar", rate, "-f", "s16le", "-"]);
    let o = run_heavy(&ffmpeg()?, &a, timeout)?;
    if !o.ok {
        return Ok(vec![]);
    }
    Ok(o.stdout.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect())
}

/// Energía del audio por segundo.
pub fn energy_profile(p: &Path) -> Vec<f64> {
    pcm(p, 8000, None, 300)
        .unwrap_or_default()
        .chunks(8000)
        .map(|c| (c.iter().map(|s| *s as f64 * *s as f64).sum::<f64>() / c.len() as f64).sqrt() / 32768.0)
        .collect()
}

fn has_ci(list: &[String], t: &str) -> bool {
    list.iter().any(|x| x.to_lowercase() == t.to_lowercase())
}

/// Añade al principio los hashtags obligatorios que falten.
pub fn require_tags(tags: &mut Vec<String>, req: &[String]) {
    for r in req.iter().rev() {
        if !has_ci(tags, r) {
            tags.insert(0, r.clone());
        }
    }
}

fn build_copy(streamer: &str, handle: &str, tags: &[String], idx: usize, score: f64) -> (String, String, Vec<String>) {
    let hooks = [
        format!("Este momento de {streamer} se salió de control"),
        format!("{streamer} no pudo creer lo que pasó en directo"),
        format!("El clip más viral de {streamer} hoy"),
        format!("La reacción de {streamer} lo dice todo"),
        format!("Mira cómo reaccionó {streamer} en pleno stream"),
    ];
    let title = hooks[(idx - 1) % hooks.len()].clone();
    let mut base = sv!["hoytambien", "clips", "directo", "viral", "reels", "shorts"];
    for t in tags {
        let c = t.to_lowercase().trim_start_matches('#').replace(' ', "");
        if !c.is_empty() && !base.contains(&c) {
            base.push(c);
        }
    }
    let hashtags: Vec<String> = base.iter().take(8).map(|t| format!("#{t}")).collect();
    let desc = format!(
        "{title}.\n\nCréditos: {streamer} ({handle})\nPuntaje viral detectado: {score:.1}/10\n\n{}",
        hashtags.join(" ")
    );
    (title, desc, hashtags)
}

fn progress(percent: f64, detail: &str, streamer: &str) {
    write_progress(Prog { active: true, stage: "momentos", percent: Some(percent), detail, streamer, ..Default::default() });
}

fn overlaps(s: f64, e: f64, used: &[(f64, f64)], slack: f64) -> bool {
    used.iter().any(|(a, b)| !(e <= a + slack || s >= b - slack))
}

/// Junta tramos que se tocan o casi, para no cargar Whisper por cada uno.
fn join_windows(w: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = vec![];
    for (a, b) in w {
        match out.last_mut() {
            Some(l) if *a <= l.1 + 5.0 => l.1 = l.1.max(*b),
            _ => out.push((*a, *b)),
        }
    }
    out
}

/// Texto ya transcrito entre `start` y `end`. Nada si el tramo no se escuchó completo.
pub fn reuse(segs: &[Seg], heard: &[(f64, f64)], start: f64, end: f64) -> Option<Vec<Seg>> {
    heard.iter().find(|(a, b)| *a <= start + 0.25 && *b >= end - 0.25)?;
    let mut out = vec![];
    for g in segs.iter().filter(|g| g.end > start && g.start < end) {
        // En los bordes solo quedan las palabras que caen dentro, repartiendo el tiempo por letras
        let total = g.text.split_whitespace().map(|w| w.chars().count()).sum::<usize>().max(1) as f64;
        let (mut t, mut words) = (g.start, vec![]);
        for w in g.text.split_whitespace() {
            let d = (g.end - g.start) * w.chars().count() as f64 / total;
            if (start..end).contains(&(t + d / 2.0)) {
                words.push(w);
            }
            t += d;
        }
        let (a, b) = (g.start.max(start) - start, g.end.min(end) - start);
        if !words.is_empty() && b > a {
            out.push(Seg { start: round(a, 2), end: round(b, 2), text: words.join(" ") });
        }
    }
    Some(out)
}

/// En videos largos transcribe solo los tramos con más energía. Devuelve también los tramos escuchados.
fn transcribe_windows(
    video: &Path, peaks: &[(usize, f64)], duration: f64, s: &Settings, log: &Logger, streamer: &str, excluded: &[(f64, f64)],
) -> (Vec<Seg>, Vec<(f64, f64)>) {
    const LEN: f64 = 55.0;
    let (Ok(ff), Ok(dir)) = (ffmpeg(), tempfile::tempdir()) else { return Default::default() };
    let mut chosen: Vec<(f64, f64)> = vec![];
    for (sec, _) in peaks {
        if chosen.len() >= 8 {
            break;
        }
        let start = (*sec as f64 - LEN * 0.4).max(0.0);
        let end = duration.min(start + LEN);
        if !overlaps(start, end, &chosen, 5.0) && !overlaps(start, end, excluded, 3.0) {
            chosen.push((start, end));
        }
    }
    chosen.sort_by(|a, b| a.0.total_cmp(&b.0));
    if saving() {
        chosen = join_windows(&chosen);
    }
    let mut out = vec![];
    let mut heard = vec![];
    for (i, (start, end)) in chosen.iter().enumerate() {
        let n = i + 1;
        progress(
            40.0 + n as f64 / chosen.len() as f64 * 30.0,
            &format!("Transcribiendo momento {n}/{} ({})...", chosen.len(), s.whisper_model),
            streamer,
        );
        let wav = dir.path().join(format!("win_{n}.wav"));
        let a = sv![
            "-v", "error", "-y", "-ss", format!("{start:.2}"), "-i", ps(video), "-t", format!("{:.2}", end - start),
            "-vn", "-ac", "1", "-ar", "16000", ps(&wav),
        ];
        if !run_heavy(&ff, &a, 60).is_ok_and(|o| o.ok) {
            continue;
        }
        let secs = ((end - start) * 3.0).max(120.0) as u64;
        let segs = whisper::transcribe(&wav, s, log, secs);
        if !segs.is_empty() {
            heard.push((*start, *end));
        }
        out.extend(segs.into_iter().map(|g| Seg {
            start: round(g.start + start, 2),
            end: round(g.end + start, 2),
            text: g.text,
        }));
    }
    (out, heard)
}

/// Pista para la IA: el estilo que mejor funciona en este canal.
fn winner_hint() -> String {
    let c = read_json(&logs().join("comunidad_cache.json")).unwrap_or(json!({}));
    arr(&c, "hook_ab")
        .iter()
        .find(|x| gb(x, "winner") && gb(x, "style"))
        .map(|w| {
            format!(
                "Dato real de este canal: el estilo '{}' está liderando en vistas promedio ({} views). Úsalo en al menos 1 clip y varía los demás para seguir probando A/B. ",
                gs(w, "style"), gf(w, "avg_views")
            )
        })
        .unwrap_or_default()
}

fn select_with_ai(segs: &[Seg], peaks: &[(usize, f64)], meta: &Value, duration: f64, s: &Settings, log: &Logger) -> Vec<Clip> {
    if segs.is_empty() || !llm::ready(s) {
        return vec![];
    }
    let lines: Vec<String> = segs.iter().map(|g| format!("[{:.1}-{:.1}] {}", g.start, g.end, g.text)).collect();
    let transcript = cut(&lines.join("\n"), 28000);
    let peaks_txt: Vec<String> = peaks.iter().take(15).map(|(t, v)| format!("{t}s (rel={v:.2})")).collect();
    let styles: Vec<&str> = HOOK_STYLES.iter().map(|x| x.0).collect();
    let schema = json!({
        "type": "object",
        "properties": {"clips": {"type": "array", "items": {
            "type": "object",
            "properties": {
                "start": {"type": "number"}, "end": {"type": "number"}, "score": {"type": "number"},
                "title": {"type": "string"}, "intro_voice": {"type": "string"},
                "hook_style": {"type": "string", "enum": styles},
                "debate_question": {"type": "string"}, "description": {"type": "string"},
                "hashtags": {"type": "array", "items": {"type": "string"}},
            },
            "required": ["start", "end", "score", "title", "intro_voice", "hook_style", "debate_question", "description", "hashtags"],
        }}},
        "required": ["clips"],
    });
    let null = Value::Null;
    let camp = meta.get("campaign").filter(|c| truthy(Some(c))).unwrap_or(&null);
    let is_camp = !camp.is_null();
    let req = strs(camp, "hashtags");
    let system = if is_camp {
        format!(
            "Eres un editor experto en clips virales para TikTok, Reels y YouTube Shorts. Estos clips son para una \
             campaña pagada de la marca '{}' en Content Rewards. Sigue AL PIE DE LA LETRA las \
             instrucciones de la marca. Elige momentos con gancho fuerte que se entiendan solos y que muestren lo que \
             la marca quiere. No cambies el sentido de lo que se dice ni inventes hechos. \
             Escribe 'title', 'description' e 'intro_voice' en el MISMO idioma en que se habla en el video. \
             'title' es un gancho corto (4 a 8 palabras). 'description' es el texto de la publicación: 1 o 2 frases y, \
             al final, OBLIGATORIAMENTE los hashtags que pide la marca. Sin emojis excesivos.",
            gs(camp, "marca")
        )
    } else {
        format!(
            "Eres un editor experto en clips virales de streamers para Facebook Reels (canal Hoy También). \
             Elige los momentos con mejor gancho, humor, polémica, sorpresa o emoción real. \
             Para 'title' (el caption grande arriba del video), escribe un GANCHO DE ALTA CURIOSIDAD (4 a 8 palabras, \
             impactante, estilo Reels viral, generando intriga sobre lo que pasa en el clip SIN revelar el remate ni mentir \
             sobre hechos falsos; por ejemplo: 'Le dio 10 segundos y pasó esto', 'Nadie esperaba su reacción en vivo', \
             'Se puso tenso cuando mencionaron esto'). \
             Para 'hook_style', clasifica cada clip en uno de: pregunta, polemica, reaccion, dato_impacto o intriga, \
             variando estilos entre los clips del mismo directo para pruebas A/B reales. {}\
             Para 'debate_question', escribe una pregunta corta (6 a 12 palabras) para publicar en comentarios y abrir debate. \
             Para 'intro_voice', escribe UNA sola oración corta (8 a 15 palabras) en español natural estilo narrador \
             que introduzca el clip antes de que pase el momento (ej. 'Mira cómo se puso la cosa cuando mencionaron a Ronaldo en vivo.'). \
             Responde SIEMPRE en español natural, sin emojis excesivos.",
            winner_hint()
        )
    };
    let brief = if is_camp {
        format!(
            "INSTRUCCIONES DE LA CAMPAÑA ({}):\n{}\nHashtags obligatorios: {}\n\n",
            gs(camp, "nombre"),
            cut(&gsd(camp, "brief", &gs(camp, "descripcion")), 6000),
            if req.is_empty() { "(ninguno)".into() } else { req.join(" ") }
        )
    } else {
        String::new()
    };
    let streamer = gsd(meta, "streamer_name", "Streamer");
    let prompt = format!(
        "{brief}Streamer: {streamer} ({})\nTítulo del directo: {}\nDuración total: {duration:.1} s\n\
         Cantidad de clips a elegir: {}\nDuración ideal por clip: entre {} y {} s\n\
         Picos fuertes de audio (referencia): {}\n\nTranscripción con tiempos:\n{transcript}\n\n\
         Devuelve SOLO un JSON válido con la clave 'clips' (cada elemento con start, end, score, title, description, hashtags), SIN solaparse.",
        gs(meta, "handle"), gs(meta, "title"), s.clips_per_stream, s.clip_min_seconds, s.clip_max_seconds, peaks_txt.join(", ")
    );
    log.log("momentos", format!("Analizando transcripción con {}...", llm::label(s)));
    let out = match llm::ask(s, "clips", &system, &prompt, &schema, 180) {
        Ok((o, who)) => {
            log.log("momentos", format!("Respondió {who}."));
            o
        }
        Err(e) => {
            log.log("momentos", format!("La IA no respondió; uso picos de audio ({e})"));
            return vec![];
        }
    };

    let clips = arr(&out, "clips");
    let raw_score = |c: &Value| c.get("score").and_then(num).unwrap_or(8.0);
    // A veces la IA puntúa de 0 a 1 en vez de 1 a 10
    let k = if !clips.is_empty() && clips.iter().map(raw_score).fold(0.0, f64::max) <= 1.0 { 10.0 } else { 1.0 };
    let mut sel = vec![];
    for (i, it) in clips.iter().take(s.clips_per_stream).enumerate() {
        let start = gf(it, "start").max(0.0);
        let mut end = it.get("end").and_then(num).unwrap_or(start + 25.0).min(duration);
        if end - start < 8.0 {
            end = duration.min(start + s.clip_min_seconds.max(15) as f64);
        }
        if end - start < 3.0 {
            continue; // fuera del video
        }
        let mut tags: Vec<String> = strs(it, "hashtags")
            .iter()
            .filter(|t| !t.trim().is_empty())
            .map(|t| format!("#{}", t.trim().trim_start_matches('#').replace(' ', "")))
            .collect();
        if is_camp {
            require_tags(&mut tags, &req);
        } else {
            require_tags(&mut tags, &sv!["#hoytambien"]);
        }
        tags.truncate(8);
        let title = gsd(it, "title", &format!("Momento viral de {streamer}")).trim().to_string();
        let raw = gs(it, "hook_style").trim().to_lowercase();
        let style = if styles.contains(&raw.as_str()) { raw } else { hook_style(&title).into() };
        let mut desc = gsd(it, "description", &title).trim().to_string();
        if is_camp {
            desc = with_missing(&desc, &req);
        } else if !desc.contains("Créditos:") {
            desc += &format!("\n\nCréditos: {} ({})\n{}", gs(meta, "streamer_name"), gs(meta, "handle"), tags.join(" "));
        }
        let q = gs(it, "debate_question").trim().to_string();
        sel.push(Clip {
            index: i + 1,
            start: round(start, 2),
            end: round(end, 2),
            duration: round(end - start, 2),
            score: round((raw_score(it) * k).clamp(1.0, 10.0), 1),
            intro_voice: gsd(it, "intro_voice", &title).trim().into(),
            debate_question: if q.is_empty() { debate_question(&style, &streamer) } else { q },
            title,
            description: desc,
            hashtags: tags,
            hook_style: style,
            segs: None,
            by_volume: false,
        });
    }
    sel
}

/// Añade al final los hashtags que el texto todavía no menciona.
pub fn with_missing(desc: &str, req: &[String]) -> String {
    let low = desc.to_lowercase();
    let miss: Vec<&str> = req.iter().filter(|h| !low.contains(&h.to_lowercase())).map(String::as_str).collect();
    if miss.is_empty() { desc.to_string() } else { format!("{}\n{}", desc.trim_end(), miss.join(" ")) }
}

pub fn detect(video: &Path, meta: &Value, s: &Settings, log: &Logger, excluded: &[(f64, f64)]) -> Result<Vec<Clip>> {
    let duration = probe_duration(video);
    if duration <= 5.0 {
        bail!("Video demasiado corto o ilegible: {}", video.display());
    }
    let who = gs(meta, "streamer_name");
    let min_len = s.clip_min_seconds.min((duration as i64).max(8));
    let max_len = s.clip_max_seconds.min((duration as i64).max(min_len));
    let target = max_len.min(min_len.max(28)) as f64;
    let min_len = min_len as f64;

    let msg = format!("Analizando energía de audio ({duration:.0} s)...");
    log.log("momentos", &msg);
    progress(15.0, &msg, &who);
    let energy = energy_profile(video);
    let max_e = Some(energy.iter().copied().fold(0.0, f64::max)).filter(|m| *m > 0.0).unwrap_or(1.0);
    let mut peaks: Vec<(usize, f64)> = energy.iter().enumerate().map(|(i, v)| (i, v / max_e)).collect();
    peaks.sort_by(|a, b| b.1.total_cmp(&a.1));
    if !excluded.is_empty() {
        log.log("momentos", format!("Excluyendo {} tramo(s) ya usados para buscar otros clips.", excluded.len()));
    }

    // «none» es elegir por volumen a propósito; en los demás casos llegar al final sin IA es un fallo
    let wanted_ai = !gb(meta, "is_demo") && s.llm_backend != "none";
    if !gb(meta, "is_demo") && llm::ready(s) && !whisper::engine(&s.whisper_model).is_empty() {
        let (segs, heard) = if duration > 720.0 && !peaks.is_empty() {
            log.log("momentos", format!("Video largo ({:.0} min): transcribiendo los 8 picos más fuertes ({})...", duration / 60.0, s.whisper_model));
            transcribe_windows(video, &peaks, duration, s, log, &who, excluded)
        } else {
            let m = format!("Transcribiendo con {} ({})...", whisper::engine(&s.whisper_model), s.whisper_model);
            log.log("momentos", &m);
            progress(40.0, &m, &who);
            let g = whisper::transcribe(video, s, log, (duration * 3.0).max(300.0) as u64);
            let heard = if g.is_empty() { vec![] } else { vec![(0.0, duration)] };
            (g, heard)
        };
        if !segs.is_empty() {
            log.log("momentos", format!("Transcripción lista ({} segmentos).", segs.len()));
            let ai = llm::label(s);
            progress(75.0, &format!("{ai} eligiendo mejores clips..."), &who);
            let mut clips = select_with_ai(&segs, &peaks, meta, duration, s, log);
            if !clips.is_empty() {
                clips.sort_by(|a, b| b.score.total_cmp(&a.score));
                // Si la IA eligió un tramo que nadie transcribió, el título es inventado: que espere revisión
                clips.iter_mut().for_each(|c| c.by_volume = !heard.iter().any(|(a, b)| c.start < *b && c.end > *a));
                if saving() {
                    clips.iter_mut().for_each(|c| c.segs = reuse(&segs, &heard, c.start, c.end));
                }
                let m = format!("La IA seleccionó {} clips virales.", clips.len());
                log.log("momentos", &m);
                progress(100.0, &m, &who);
                return Ok(clips);
            }
        }
    }

    let streamer = gsd(meta, "streamer_name", "Streamer");
    let handle = gsd(meta, "handle", "@streamer");
    let tags = strs(meta, "tags");
    let make = |idx: usize, start: f64, end: f64, score: f64| {
        let (title, description, hashtags) = build_copy(&streamer, &handle, &tags, idx, score);
        let style = hook_style(&title);
        Clip {
            index: idx,
            start: round(start, 2),
            end: round(end, 2),
            duration: round(end - start, 2),
            score,
            debate_question: debate_question(style, &streamer),
            title,
            description,
            hashtags,
            intro_voice: String::new(),
            hook_style: style.into(),
            segs: None,
            by_volume: wanted_ai,
        }
    };
    let mut clips: Vec<Clip> = vec![];
    if energy.is_empty() {
        // Sin audio legible: tramos repartidos por el video
        let n = ((duration / target) as usize).max(1).min(s.clips_per_stream).max(1);
        for i in 0..n {
            let start = round(i as f64 * duration / n as f64, 2);
            clips.push(make(i + 1, start, duration.min(start + target), 7.0));
        }
    } else {
        let mut used = excluded.to_vec();
        for (sec, rel) in &peaks {
            if clips.len() >= s.clips_per_stream {
                break;
            }
            let mut start = (*sec as f64 - target * 0.35).max(0.0);
            let end = duration.min(start + target);
            if end - start < min_len {
                start = (end - min_len).max(0.0);
            }
            if overlaps(start, end, &used, 3.0) {
                continue;
            }
            used.push((start, end));
            clips.push(make(clips.len() + 1, start, end, round((5.5 + rel * 4.5).min(10.0), 1)));
        }
    }
    clips.sort_by(|a, b| b.score.total_cmp(&a.score));
    log.log("momentos", format!("Detectados {} momentos destacados.", clips.len()));
    if wanted_ai {
        log.log("momentos", "Sin transcripción o sin IA: estos clips esperan revisión y no se publican solos.");
    }
    Ok(clips)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estilos() {
        assert_eq!(hook_style("¿Quién ganó?"), "pregunta");
        assert_eq!(hook_style("Mira cómo reaccionó X en pleno stream"), "reaccion");
        assert_eq!(hook_style("Se puso tenso en vivo"), "polemica");
        assert_eq!(hook_style("Perdió 3 millones"), "dato_impacto");
        assert_eq!(hook_style("Nadie lo esperaba"), "intriga");
    }

    #[test]
    fn hashtags_obligatorios() {
        let mut t = sv!["#b", "#Ad"];
        require_tags(&mut t, &sv!["#ad", "#marca"]);
        assert_eq!(t, ["#marca", "#b", "#Ad"]);
        assert_eq!(with_missing("Hola #AD", &sv!["#ad", "#x"]), "Hola #AD\n#x");
    }

    #[test]
    fn reutiliza_transcripcion() {
        assert_eq!(join_windows(&[(0.0, 55.0), (58.0, 100.0), (200.0, 255.0)]), [(0.0, 100.0), (200.0, 255.0)]);
        let g = [
            Seg { start: 8.0, end: 12.0, text: "aaaa bbbb".into() },
            Seg { start: 12.0, end: 15.0, text: "dentro".into() },
            Seg { start: 40.0, end: 42.0, text: "fuera".into() },
        ];
        let r = reuse(&g, &[(0.0, 55.0)], 10.0, 30.0).unwrap();
        assert_eq!(r.iter().map(|s| (s.start, s.end, s.text.as_str())).collect::<Vec<_>>(), [(0.0, 2.0, "bbbb"), (2.0, 5.0, "dentro")]);
        assert!(reuse(&g, &[(0.0, 20.0)], 10.0, 30.0).is_none());
    }

    #[test]
    fn solapes() {
        assert!(overlaps(10.0, 20.0, &[(15.0, 30.0)], 3.0));
        assert!(!overlaps(10.0, 17.0, &[(15.0, 30.0)], 3.0));
    }

    /// Qué momentos y títulos elige cada IA con la misma transcripción. Se corre a mano:
    /// PRUEBA_VIDEO=.../source.mp4 PRUEBA_IAS=claude_code:sonnet,agy:gemini-helium-medium cargo test --release elegir -- --ignored --nocapture
    /// Guarda la transcripción en logs/ para no repetirla; los tokens quedan en logs/ia.jsonl.
    #[test]
    #[ignore]
    fn elegir() {
        load_env();
        let video = std::path::PathBuf::from(std::env::var("PRUEBA_VIDEO").unwrap());
        let folder = video.parent().unwrap();
        let name = folder.file_name().unwrap().to_string_lossy().to_string();
        let meta = read_json(&folder.join("metadata.json")).unwrap();
        let s = Settings::load();
        let log = Logger::new(logs().join("prueba.log"));
        let duration = probe_duration(&video);
        let energy = energy_profile(&video);
        let max = energy.iter().copied().fold(0.0, f64::max).max(1e-9);
        let mut peaks: Vec<(usize, f64)> = energy.iter().enumerate().map(|(i, v)| (i, v / max)).collect();
        peaks.sort_by(|a, b| b.1.total_cmp(&a.1));
        let cache = logs().join(format!("texto_{name}.json"));
        if !cache.exists() {
            let (g, heard) = transcribe_windows(&video, &peaks, duration, &s, &log, "prueba", &[]);
            let g: Vec<Value> = g.iter().map(|x| json!([x.start, x.end, x.text])).collect();
            write_json(&cache, &json!({"segs": g, "heard": heard})).unwrap();
        }
        let v = read_json(&cache).unwrap();
        let f = |x: &Value| x.as_f64().unwrap();
        let segs: Vec<Seg> =
            arr(&v, "segs").iter().map(|x| Seg { start: f(&x[0]), end: f(&x[1]), text: x[2].as_str().unwrap().into() }).collect();
        for ia in std::env::var("PRUEBA_IAS").unwrap_or_default().split(',').filter(|x| !x.is_empty()) {
            let s = llm::for_replies(&Settings { replies_ai: ia.into(), backup_ai: "none".into(), ..s.clone() });
            println!("\n=== {name} · {ia}");
            for c in select_with_ai(&segs, &peaks, &meta, duration, &s, &log) {
                let ok = arr(&v, "heard").iter().any(|h| c.start < f(&h[1]) && c.end > f(&h[0]));
                println!("{:.0}-{:.0} ({:.0} s) {:.1} {} | {} | {} | transcrito: {ok}", c.start, c.end, c.duration, c.score, c.title, c.intro_voice, c.hook_style);
            }
        }
    }
}
