//! Aviso local de posible música protegida: compresión, pausas, ritmo y sonido fuera de los subtítulos.
use crate::clipper::pcm;
use crate::re;
use crate::util::*;
use serde_json::{Value, json};
use std::path::Path;

/// Tramos (inicio, fin) de un .srt.
pub fn srt_times(line: &str) -> Option<(f64, f64)> {
    let m = re!(r"(\d\d):(\d\d):(\d\d)[,.](\d{3})\s*-->\s*(\d\d):(\d\d):(\d\d)[,.](\d{3})").captures(line)?;
    let n = |i: usize| m[i].parse::<f64>().unwrap_or(0.0);
    let t = |i: usize| n(i) * 3600.0 + n(i + 1) * 60.0 + n(i + 2) + n(i + 3) / 1000.0;
    Some((t(1), t(5)))
}

fn low(reason: &str) -> Value {
    json!({"risk": "bajo", "score": 0, "reason": reason, "metrics": {}, "checked_at": now_iso()})
}

pub fn analyze(media: &Path, srt: Option<&Path>) -> Value {
    if !media.is_file() {
        return low("Sin pista de audio analizable.");
    }
    let ranges: Vec<(f64, f64)> = srt
        .and_then(read_lossy)
        .map(|t| t.lines().filter_map(srt_times).filter(|(s, e)| e > s).collect())
        .unwrap_or_default();
    match pcm(media, 8000, Some(90), 30) {
        Ok(s) if s.len() >= 8000 => score(&s, &ranges),
        Ok(_) => low("Sin pista de audio analizable."),
        Err(_) => low("No se pudo leer el audio para revisión."),
    }
}

fn score(samples: &[i16], ranges: &[(f64, f64)]) -> Value {
    let sq = |c: &[i16]| c.iter().map(|x| *x as f64 * *x as f64).sum::<f64>();
    let or1 = |v: f64| if v == 0.0 { 1.0 } else { v };
    let peak = or1(samples.iter().map(|x| (*x as i32).abs()).max().unwrap_or(0) as f64);
    let rms = or1((sq(samples) / samples.len() as f64).sqrt());
    let crest = round(20.0 * (peak / rms).log10(), 2);

    // Volumen cada 0.1 s
    let env: Vec<f64> = samples.chunks_exact(800).map(|c| (sq(c) / 800.0).sqrt()).collect();
    let db = |d: f64| 32768.0 * 10f64.powf(d / 20.0);
    let n = env.len().max(1);
    let silence = round(env.iter().filter(|r| **r < db(-36.0)).count() as f64 / n as f64, 3);

    // Ritmo: cuánto se parece el volumen a sí mismo 0.4 a 0.8 s después
    let mean = env.iter().sum::<f64>() / n as f64;
    let c: Vec<f64> = env.iter().map(|e| e - mean).collect();
    let var: f64 = c.iter().map(|x| x * x).sum();
    let beat = if var > 1e-6 && n > 16 {
        let best = (4..9).map(|lag| c.iter().zip(&c[lag..]).map(|(a, b)| a * b).sum::<f64>() / var).fold(0.0, f64::max);
        round(best.clamp(0.0, 1.0), 3)
    } else {
        0.0
    };

    let mut outside = 0.0;
    if !ranges.is_empty() {
        let loud: Vec<f64> =
            env.iter().enumerate().filter(|(_, r)| **r >= db(-28.0)).map(|(i, _)| i as f64 * 0.1 + 0.05).collect();
        let out = loud.iter().filter(|t| !ranges.iter().any(|(s, e)| s - 0.15 <= **t && **t <= e + 0.15)).count();
        if !loud.is_empty() {
            outside = round(out as f64 / loud.len() as f64, 3);
        }
    }

    let mut pts = 0;
    let mut why: Vec<String> = vec![];
    if crest < 9.5 {
        pts += 32;
        why.push(format!("audio muy comprimido ({crest:.1} dB)"));
    } else if crest < 11.2 {
        pts += 20;
        why.push(format!("compresión típica de música ({crest:.1} dB)"));
    } else if crest < 12.8 {
        pts += 8;
    }
    if silence < 0.03 {
        pts += 28;
        why.push("sin pausas de voz".into());
    } else if silence < 0.08 {
        pts += 18;
        why.push("muy pocas pausas de voz".into());
    } else if silence < 0.12 {
        pts += 8;
    }
    if beat >= 0.48 {
        pts += 28;
        why.push(format!("ritmo repetitivo marcado ({beat:.2})"));
    } else if beat >= 0.30 {
        pts += 16;
        why.push(format!("posible ritmo de fondo ({beat:.2})"));
    } else if beat >= 0.20 {
        pts += 6;
    }
    if outside >= 0.45 {
        pts += 22;
        why.push(format!("{}% de audio fuerte sin voz", (outside * 100.0) as i64));
    } else if outside >= 0.28 {
        pts += 12;
        why.push(format!("{}% de audio fuera de diálogo", (outside * 100.0) as i64));
    }
    let pts = pts.min(100);
    let reasons = |d: &str| if why.is_empty() { d.to_string() } else { why.join(", ") };
    let (risk, reason) = if pts >= 65 {
        ("alto", format!("Posible música con copyright: {}", reasons("audio continuo denso.")))
    } else if pts >= 35 {
        ("medio", format!("Posible música de fondo: {}", reasons("conviene revisar el audio.")))
    } else {
        ("bajo", "Audio predominantemente de voz o pausas naturales.".into())
    };
    json!({
        "risk": risk, "score": pts, "reason": reason,
        "metrics": {"crest_db": crest, "silence_ratio": silence, "beat_strength": beat, "non_speech_audio_ratio": outside},
        "checked_at": now_iso(),
    })
}
