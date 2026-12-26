//! Transcripción local. Usa whisper.cpp si está instalado con su modelo; si no, el ayudante de faster-whisper.
use crate::config::*;
use crate::sv;
use crate::util::*;
use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Clone, Debug)]
pub struct Seg {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

fn helper() -> PathBuf {
    ROOT.join("hoyclips/whisper_helper.py")
}

/// Python con faster-whisper. Se comprueba una vez: importarlo tarda y el panel pregunta cada pocos segundos.
fn python() -> Option<String> {
    static CACHE: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((t, v)) = c.as_ref() {
        if v.is_some() || t.elapsed().as_secs() < 60 {
            return v.clone();
        }
    }
    let mut cands: Vec<PathBuf> = vec![];
    let own = env("WHISPER_PYTHON");
    if !own.is_empty() {
        cands.push(own.into());
    }
    let parent = ROOT.parent().unwrap_or(&ROOT).to_path_buf();
    for v in [".venv-voz", ".venv"] {
        cands.extend([ROOT.join(v).join("bin/python"), parent.join(v).join("bin/python")]);
    }
    let found = cands.into_iter().filter(|_| helper().is_file()).find(|p| {
        p.exists() && run(&mut args(&ps(p), &sv!["-c", "import faster_whisper"]), None, 30).is_ok_and(|o| o.ok)
    });
    let found = found.map(|p| ps(&p));
    *c = Some((Instant::now(), found.clone()));
    found
}

fn model_dirs() -> Vec<PathBuf> {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    vec![ROOT.join("modelos"), home.join(".cache/whisper.cpp")]
}

/// whisper-cli, el modelo elegido y, si está, el detector de voz.
fn cpp(model: &str) -> Option<(String, PathBuf, Option<PathBuf>)> {
    let bin = find_bin("whisper-cli")?;
    let files: Vec<PathBuf> = model_dirs().iter().flat_map(|d| ls(d)).filter(|p| ext(p) == "bin").collect();
    let exact = format!("ggml-{model}");
    let m = files
        .iter()
        .find(|p| stem(p) == exact)
        .or_else(|| files.iter().find(|p| stem(p).strip_prefix(&exact).is_some_and(|r| r.starts_with("-q"))))?;
    let vad = files.iter().find(|p| stem(p).starts_with("ggml-silero")).cloned();
    Some((bin, m.clone(), vad))
}

pub fn engine(model: &str) -> &'static str {
    if cpp(model).is_some() {
        "whisper.cpp"
    } else if python().is_some() {
        "faster-whisper"
    } else {
        ""
    }
}

pub fn available() -> bool {
    !engine(&env_or("WHISPER_MODEL", "small")).is_empty()
}

pub fn srt_time(sec: f64) -> String {
    let ms = (sec.max(0.0) * 1000.0).round() as i64;
    format!("{:02}:{:02}:{:02},{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

pub fn to_srt(segs: &[Seg]) -> String {
    segs.iter()
        .enumerate()
        .map(|(i, s)| format!("{}\n{} --> {}\n{}\n", i + 1, srt_time(s.start), srt_time(s.end), s.text))
        .collect::<Vec<_>>()
        .join("\n")
}

fn with_cpp(media: &Path, model: &str, secs: u64) -> Result<Vec<Seg>> {
    let (bin, model, vad) = cpp(model).ok_or_else(|| anyhow!("falta whisper.cpp o su modelo"))?;
    let dir = tempfile::tempdir()?;
    let wav = dir.path().join("a.wav");
    let a = sv!["-v", "error", "-y", "-i", ps(media), "-vn", "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le", ps(&wav)];
    let o = run(&mut args(&ffmpeg()?, &a), None, 120)?;
    if !o.ok {
        bail!("no se pudo leer el audio: {}", tail(&o.stderr, 180));
    }
    let out = dir.path().join("t");
    let mut a = sv!["-m", ps(&model), "-f", ps(&wav), "-l", "auto", "-bs", "1", "-bo", "1", "-np", "-oj", "-of", ps(&out)];
    if let Some(v) = vad {
        a.extend(sv!["--vad", "-vm", ps(&v)]);
    }
    let o = run(&mut args(&bin, &a), None, secs)?;
    let raw = read_lossy(&out.with_extension("json"));
    let d: Value = match raw {
        Some(r) if o.ok => serde_json::from_str(&r)?,
        _ => bail!("{}", tail(&o.stderr, 180)),
    };
    Ok(arr(&d, "transcription")
        .iter()
        .map(|s| Seg {
            start: round(gf(&s["offsets"], "from") / 1000.0, 2),
            end: round(gf(&s["offsets"], "to") / 1000.0, 2),
            text: gs(s, "text").trim().to_string(),
        })
        .filter(|s| !s.text.is_empty())
        .collect())
}

fn with_python(media: &Path, model: &str, secs: u64) -> Result<Vec<Seg>> {
    let py = python().ok_or_else(|| anyhow!("falta faster-whisper"))?;
    let dir = tempfile::tempdir()?;
    let out = dir.path().join("t.json");
    let o = run(&mut args(&py, &sv![ps(&helper()), ps(media), ps(&out), "--model", model]), None, secs)?;
    let d = read_json(&out).filter(|_| o.ok).ok_or_else(|| anyhow!("{}", tail(&o.stderr, 180)))?;
    Ok(arr(&d, "segments").iter().map(|s| Seg { start: gf(s, "start"), end: gf(s, "end"), text: gs(s, "text") }).collect())
}

/// Transcribe un archivo; ante un fallo lo anota y devuelve una lista vacía.
pub fn transcribe(media: &Path, s: &Settings, log: &Logger, secs: u64) -> Vec<Seg> {
    let r = match engine(&s.whisper_model) {
        "" => return vec![],
        "whisper.cpp" => with_cpp(media, &s.whisper_model, secs),
        _ => with_python(media, &s.whisper_model, secs),
    };
    r.unwrap_or_else(|e| {
        log.log("momentos", format!("Transcripción omitida: {e}"));
        vec![]
    })
}

/// Subtítulos de un clip.
pub fn clip_srt(clip: &Path, srt: &Path, s: &Settings, log: &Logger) -> bool {
    if !s.auto_subtitles {
        return false;
    }
    if engine(&s.whisper_model).is_empty() {
        log.log("editor", "Whisper no disponible; clip se exporta sin subtítulos quemados.");
        return false;
    }
    let segs = transcribe(clip, s, log, 300);
    !segs.is_empty() && write_atomic(srt, to_srt(&segs).as_bytes()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formato_srt() {
        let s = [Seg { start: 0.0, end: 1.5, text: "Hola".into() }, Seg { start: 3661.25, end: 3662.0, text: "fin".into() }];
        assert_eq!(to_srt(&s), "1\n00:00:00,000 --> 00:00:01,500\nHola\n\n2\n01:01:01,250 --> 01:01:02,000\nfin\n");
    }
}
