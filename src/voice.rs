//! Voz de introducción: ElevenLabs y, si falla, la voz gratuita de Edge.
use crate::config::*;
use crate::http;
use crate::util::*;
use anyhow::{Result, anyhow, bail};
use msedge_tts::tts::{SpeechConfig, client::connect};
use serde_json::json;
use std::path::Path;

fn elevenlabs(text: &str, out: &Path) -> Result<()> {
    let local = local_env();
    let get = |k: &str| {
        let v = env(k);
        if v.is_empty() { local.get(k).cloned().unwrap_or_default() } else { v }
    };
    let (key, voice) = (get("ELEVENLABS_API_KEY"), get("ELEVENLABS_NARRATOR_VOICE_ID"));
    if key.is_empty() || voice.is_empty() {
        bail!("falta la clave o la voz");
    }
    let model = Some(get("ELEVENLABS_MODEL")).filter(|m| !m.is_empty()).unwrap_or("eleven_multilingual_v2".into());
    let body = json!({"text": text, "model_id": model, "voice_settings": {"stability": 0.45, "similarity_boost": 0.78}});
    let r = http::post_json(
        &format!("https://api.elevenlabs.io/v1/text-to-speech/{voice}"),
        &[("xi-api-key", &key), ("Accept", "audio/mpeg")],
        &body,
        60,
    )?;
    if !r.ok() {
        bail!("HTTP {}", r.code);
    }
    save(out, &r.body)
}

fn save(out: &Path, audio: &[u8]) -> Result<()> {
    if audio.len() <= 1024 {
        bail!("audio vacío");
    }
    write_atomic(out, audio)
}

fn edge(text: &str, out: &Path, voice: &str) -> Result<()> {
    let cfg = SpeechConfig {
        voice_name: voice.into(),
        audio_format: "audio-24khz-48kbitrate-mono-mp3".into(),
        pitch: 0,
        rate: 8,
        volume: 0,
    };
    // La conexión no tiene límite de tiempo propio: va en otro hilo para no dejar pegado el render
    let (tx, rx) = std::sync::mpsc::channel();
    let text = text.to_string();
    std::thread::spawn(move || {
        let r = connect().and_then(|mut c| c.synthesize(&text, &cfg)).map(|a| a.audio_bytes).map_err(|e| anyhow!("{e:?}"));
        let _ = tx.send(r);
    });
    let audio = rx.recv_timeout(std::time::Duration::from_secs(60)).map_err(|_| anyhow!("sin respuesta en 60 s"))??;
    save(out, &audio)
}

pub fn provider() -> String {
    env_or("VOICE_PROVIDER", "elevenlabs").to_lowercase()
}

pub fn synthesize(text: &str, out: &Path, voice: &str, log: &Logger) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    if provider() == "elevenlabs" {
        match elevenlabs(text, out) {
            Ok(()) => return true,
            Err(e) => log.log("editor", format!("ElevenLabs omitido ({e}); uso respaldo Edge TTS.")),
        }
    }
    edge(text, out, voice).map_err(|e| log.log("editor", format!("Voz en off omitida: {e}"))).is_ok()
}
