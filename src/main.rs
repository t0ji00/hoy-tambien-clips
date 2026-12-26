//! Hoy También Clips: busca directos, saca los mejores momentos, los edita y los publica.
mod campanas;
mod clipper;
mod comunidad;
mod conexiones;
mod config;
mod copyright;
mod downloader;
mod draw;
mod editor;
mod effects;
mod facebook;
mod haar;
mod horario;
mod http;
mod llm;
mod panel;
mod piloto;
mod pipeline;
mod publisher;
mod radar;
mod tiktok;
mod util;
mod voice;
mod whisper;
mod youtube;

use anyhow::{Context, Result, bail};

const HELP: &str = "Hoy También Clips

  hoyclips panel                 abre el panel en http://localhost:8770
  hoyclips youtube               autoriza el canal de YouTube
  hoyclips --mode auto           busca directos nuevos y saca clips
  hoyclips --mode url  --url ENLACE [--streamer NOMBRE]
  hoyclips --mode file --file VIDEO [--streamer NOMBRE]

Opciones: --filter ID   --campaign ID   --demo   --clean   --exclude-used";

fn options(args: &[String]) -> Result<pipeline::Options> {
    let mut o = pipeline::Options { mode: "auto".into(), ..Default::default() };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let slot = match a.as_str() {
            "--demo" => {
                o.demo = true;
                continue;
            }
            "--clean" => {
                o.clean = true;
                continue;
            }
            "--exclude-used" => {
                o.exclude_used = true;
                continue;
            }
            "--mode" => &mut o.mode,
            "--url" => &mut o.url,
            "--file" => &mut o.file,
            "--streamer" => &mut o.streamer,
            "--filter" => &mut o.filter,
            "--campaign" => &mut o.campaign,
            _ => bail!("Opción desconocida: {a}"),
        };
        *slot = it.next().with_context(|| format!("Falta el valor de {a}"))?.clone();
    }
    // Sin esto, un modo incompleto terminaría buscando directos por su cuenta
    match o.mode.as_str() {
        "auto" => {}
        "url" if !o.url.is_empty() => {}
        "file" if !o.file.is_empty() => {}
        "url" | "file" => bail!("Falta --{} con --mode {}", o.mode, o.mode),
        m => bail!("Modo no válido: {m}"),
    }
    Ok(o)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args.first().map(String::as_str) {
        None | Some("-h" | "--help") => {
            println!("{HELP}");
            Ok(true)
        }
        Some("panel") => panel::serve().map(|_| true),
        Some("youtube") => youtube::connect_interactive().map(|_| true),
        Some(_) => options(&args).map(|o| pipeline::run_pipeline(&o)),
    };
    match r {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("Error: {e:#}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opciones() {
        let o = options(&sv!["--mode", "url", "--url", "https://a", "--clean"]).unwrap();
        assert!(o.clean && o.url == "https://a");
        assert!(options(&sv!["--mode", "url"]).is_err() && options(&sv!["--nada"]).is_err());
    }
}
