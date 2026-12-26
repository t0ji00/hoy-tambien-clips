//! Piloto automático: cada 5 minutos vigila la tarea en curso, sube los clips listos
//! y, si no queda nada por subir, arranca el siguiente contenido (uno a la vez).
//! Los clips de campañas pagadas nunca se suben solos.
use crate::config::*;
use crate::horario::{self, DEFAULT_HOURS};
use crate::util::*;
use crate::{panel, publisher, sv, tiktok};
use chrono::{DateTime, Duration, Local};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};

const CADA: std::time::Duration = std::time::Duration::from_secs(300);
const MAX_INTENTOS: i64 = 3;
/// Minutos sin avanzar para dar una tarea por pegada. En bajo consumo, transcribir un video entero pasa de una hora.
fn stuck_min() -> i64 {
    if low_power() { 240 } else { 90 }
}
const MIN_LIBRE_GB: f64 = 20.0;
const MAX_POR_REVISAR: usize = 10;
/// Con los núcleos de bajo consumo la tanda tarda más: la siguiente arranca cuando queda este rato de clips por subir.
const ANTES_MIN: i64 = 150;
/// Con menos minutos que estos para necesitar un clip nuevo se trabaja a velocidad normal; con los otros se vuelve a ahorrar.
const RESERVA_CORTA: i64 = 75;
const RESERVA_BUENA: i64 = 105;

fn file() -> PathBuf {
    logs().join("piloto_estado.json")
}

static STATE: Mutex<()> = Mutex::new(());

fn read_state() -> Value {
    let mut st = json!({
        "activo": false, "separacion_min": 0, "max_dia": 50, "usar_horas_pico": false, "horas_pico": DEFAULT_HOURS,
        "trabajos": [], "tarea": null, "subidas": [], "fallos_seguidos": 0, "no_buscar_antes": "",
        "ultima_revision": "", "estado": "", "historial": [],
    });
    publisher::merge(&mut st, &read_json(&file()).unwrap_or_default());
    st
}

pub fn load_state() -> Value {
    let _g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    read_state()
}

fn edit(f: impl FnOnce(&mut Value)) {
    let _g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let mut st = read_state();
    f(&mut st);
    let _ = write_json(&file(), &st);
}

pub fn update(fields: Value) {
    edit(|st| publisher::merge(st, &fields));
}

/// Guarda el estado actual; al historial solo van los cambios.
fn note(msg: impl Into<String>) {
    let msg = msg.into();
    let now = now_iso();
    edit(|st| {
        let mut h = arr(st, "historial").to_vec();
        if h.first().map(|x| gs(x, "msg")).as_ref() != Some(&msg) {
            h.insert(0, json!({"at": now, "msg": msg}));
        }
        h.truncate(40);
        publisher::merge(st, &json!({"estado": msg, "ultima_revision": now, "historial": h}));
    });
}

/// Tareas vivas, aunque las haya lanzado otro panel o la terminal.
pub fn running_pids() -> Vec<u32> {
    run(&mut args("pgrep", &sv!["-f", "hoyclips --mode"]), None, 10)
        .map(|o| o.text().split_whitespace().filter_map(|p| p.parse().ok()).collect())
        .unwrap_or_default()
}

pub fn add_job(job: &Value) {
    let key = |j: &Value| (gsd(j, "file", &gs(j, "url")), gs(j, "campaign"));
    edit(|st| {
        let mut jobs = arr(st, "trabajos").to_vec();
        if job.is_object() && !jobs.iter().any(|j| key(j) == key(job)) {
            let mut j = job.clone();
            j["intentos"] = json!(0);
            jobs.push(j);
        }
        st["trabajos"] = json!(jobs);
    });
}

// --- Ciclo ---------------------------------------------------------------------------

static WAKE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

pub fn wake() {
    *WAKE.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
    WAKE.1.notify_all();
}

fn wait(d: std::time::Duration) {
    let g = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
    let (mut g, _) = WAKE.1.wait_timeout_while(g, d, |w| !*w).unwrap_or_else(|e| e.into_inner());
    *g = false;
}

pub fn start() {
    std::thread::spawn(|| {
        wait(std::time::Duration::from_secs(15));
        loop {
            if gb(&load_state(), "activo") && std::panic::catch_unwind(tick).is_err() {
                note("Error en la revisión; lo intento de nuevo en 5 minutos.");
            }
            wait(CADA);
        }
    });
}

fn clock(d: DateTime<Local>) -> String {
    d.format("%I:%M %p").to_string()
}

fn recent(st: &Value) -> Vec<Value> {
    let from = Local::now() - Duration::hours(24);
    arr(st, "subidas").iter().filter(|s| parse_dt(&vs(s)).is_some_and(|d| d > from)).cloned().collect()
}

fn peak_hours(st: &Value) -> Vec<u32> {
    let h: Vec<u32> = arr(st, "horas_pico").iter().filter_map(num).filter(|h| (0.0..24.0).contains(h)).map(|h| h as u32).collect();
    if h.is_empty() { DEFAULT_HOURS.to_vec() } else { h }
}

fn send_tiktok(st: &Value) {
    let (sent, error) = tiktok::send_pending(&log(), gi(st, "separacion_min"));
    if sent > 0 {
        note(format!("TikTok: {sent} clip(s) publicados."));
    } else if !error.is_empty() {
        note(format!("TikTok: {error}"));
    }
}

fn log() -> Logger {
    Logger::new(logs().join("piloto.txt"))
}

/// Solo puede ir a YouTube.
fn only_youtube(rules: &publisher::Rules, clip: &Value) -> bool {
    let b = rules.blocked(clip);
    b.contains("facebook") && b.contains("tiktok")
}

/// Clips que se pueden subir ya.
fn ready_clips<'a>(queue: &'a [Value], rules: &publisher::Rules, blocked: bool) -> Vec<&'a Value> {
    queue
        .iter()
        .filter(|c| gs(c, "status") == "aprobado" && !gb(c, "campaign") && !publisher::held_for_music(c))
        // Los que solo pueden ir a YouTube esperan a que se levante el límite
        .filter(|c| !blocked || !only_youtube(rules, c))
        .collect()
}

/// Minutos hasta que haga falta un clip nuevo para no saltarse una subida. Nada si no hay ritmo que cuidar.
fn reserve_min() -> Option<i64> {
    let st = load_state();
    let gap = gi(&st, "separacion_min");
    if !gb(&st, "activo") || gap <= 0 {
        return None;
    }
    let n = ready_clips(&load_queue(), &publisher::Rules::load(), publisher::youtube_blocked().is_some()).len() as i64;
    let last = recent(&st).iter().filter_map(|x| parse_dt(&vs(x))).max();
    let wait = last.map_or(0, |d| (d + Duration::minutes(gap) - Local::now()).num_minutes().max(0));
    Some(wait + n * gap)
}

fn slow_ok(reserve: Option<i64>, was_slow: bool) -> bool {
    reserve.is_none_or(|m| m >= if was_slow { RESERVA_CORTA } else { RESERVA_BUENA })
}

/// ¿Hay clips de sobra para trabajar despacio? Lo consultan las tareas mientras editan y transcriben.
pub fn can_go_slow() -> bool {
    static LAST: Mutex<Option<bool>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let r = reserve_min();
    let slow = slow_ok(r, last.unwrap_or(false));
    if *last != Some(slow) {
        *last = Some(slow);
        let left = r.map_or("sin ritmo que cuidar".into(), |m| format!("reserva de {m} min"));
        log().log("consumo", format!("{} ({left}).", if slow { "Núcleos de bajo consumo" } else { "Velocidad normal" }));
    }
    slow
}

fn tick() {
    let now = Local::now();
    let s = Settings::load();

    // 1. Con una tarea corriendo se vigila; en bajo consumo, además se sigue subiendo
    let pids = running_pids();
    let busy = !pids.is_empty() || panel::is_running();
    if busy {
        let p = read_progress();
        let stuck = parse_dt(&gs(&p, "updated_at")).is_some_and(|d| now - d > Duration::minutes(stuck_min()));
        if stuck && !pids.is_empty() {
            pids.iter().for_each(|p| panel::terminate(*p));
            note(format!("La tarea llevaba más de {} min sin avanzar; la detuve y la reintento luego.", stuck_min()));
        } else {
            note(format!("Trabajando: {} · {}", gsd(&p, "streamer", "contenido"), gsd(&p, "stage", "iniciando")));
        }
        if stuck || !low_power() {
            return;
        }
    } else {
        close_job();
    }
    send_tiktok(&load_state());

    let st = load_state();
    let queue = load_queue();
    let rules = publisher::Rules::load();
    let blocked = publisher::youtube_blocked().is_some();
    let mut ready = ready_clips(&queue, &rules, blocked);
    ready.sort_by_key(|c| (gs(c, "created_at"), gs(c, "clip_id")));

    // 2. Subir los clips listos
    let today = recent(&st);
    let (gap, max) = (gi(&st, "separacion_min"), gi(&st, "max_dia").max(0) as usize);
    let next = today.iter().filter_map(|x| parse_dt(&vs(x))).max().map(|d| d + Duration::minutes(gap));
    let networks = !s.publish_platforms.is_empty() || tiktok::active();
    let hours = peak_hours(&st);
    let peak = !gb(&st, "usar_horas_pico") || horario::is_peak(&hours, now);
    let can = networks && s.auto_publish && peak && today.len() < max && next.is_none_or(|n| now >= n);
    if can && !ready.is_empty() {
        let n = if gap == 0 { max - today.len() } else { 1 };
        for c in ready.iter().take(n) {
            if !gb(&load_state(), "activo") {
                return note("Apagado; dejé de subir.");
            }
            publish(c, &s, &rules);
        }
        return send_tiktok(&load_state());
    }
    if busy {
        return;
    }
    let searching = parse_dt(&gs(&st, "no_buscar_antes")).is_none_or(|d| now >= d);
    if !ready.is_empty() && low_power() && searching && start_early(ready.len(), gap) {
        return next_job(&queue, now);
    }
    if !ready.is_empty() {
        let n = ready.len();
        return note(if !networks {
            format!("{n} clip(s) listos, pero no hay ninguna red activa en Conexiones.")
        } else if !s.auto_publish {
            format!("{n} clip(s) aprobados, pero la auto-subida está apagada.")
        } else if !peak {
            let t = horario::next_peak(&hours, now);
            let day = if t.date_naive() == now.date_naive() { "" } else { "mañana " };
            format!("{n} clip(s) en espera de hora pico; próxima ventana a las {day}{}.", clock(t))
        } else if today.len() >= max {
            format!("Tope de {max} clips en 24 h alcanzado; quedan {n} en espera.")
        } else {
            format!("{n} clip(s) en espera; el próximo sube a las {}.", next.map(clock).unwrap_or_default())
        });
    }
    if can && !blocked && !publisher::youtube_pending().is_empty() {
        let n = if gap == 0 { (max - today.len()).min(5) } else { 1 };
        let r = publisher::retry_youtube(&s, &log(), n);
        let up = gi(&r, "subidos");
        edit(|st| {
            let mut v = recent(st);
            v.extend(vec![json!(iso(now)); up.max(1) as usize]);
            st["subidas"] = json!(v);
        });
        if up > 0 {
            note(format!("Subí a YouTube {up} clip(s) atrasado(s); quedan {}.", gi(&r, "pendientes")));
        }
    }

    // 3. Arrancar el siguiente contenido
    next_job(&queue, now);
}

/// ¿Quedan tan pocos clips que conviene ir preparando los siguientes?
fn start_early(ready: usize, gap: i64) -> bool {
    ready as i64 * gap <= ANTES_MIN
}

fn publish(clip: &Value, s: &Settings, rules: &publisher::Rules) {
    let id = gs(clip, "clip_id");
    let title = gsd(clip, "title", &id);
    edit(|st| {
        let mut v = recent(st);
        v.push(json!(now_iso()));
        st["subidas"] = json!(v);
    });
    note(format!("Subiendo: {}", cut(&title, 70)));
    let mut err = match publisher::publish(&id, s, &log(), None) {
        Ok(r) if ["publicado", "publicado_prueba"].contains(&gs(&r, "status").as_str()) => {
            let mut last: Vec<(String, bool)> = vec![];
            for l in arr(&r, "publish_log") {
                let p = gs(l, "platform");
                match last.iter_mut().find(|x| x.0 == p) {
                    Some(x) => x.1 = gb(l, "ok"),
                    None => last.push((p, gb(l, "ok"))),
                }
            }
            let ok: Vec<String> = last.into_iter().filter(|x| x.1).map(|x| x.0).collect();
            return note(format!("Subido ({}): {}", ok.join(", "), cut(&title, 70)));
        }
        Ok(_) => "ninguna red lo aceptó".to_string(),
        Err(e) => cut(&e.to_string(), 160),
    };
    if publisher::youtube_blocked().is_some() && only_youtube(rules, clip) {
        return note("YouTube puso un límite de subidas; los clips esperan y se reintentan solos.");
    }
    let _ = edit_clip(&id, |c| {
        if gs(c, "status") != "aprobado" {
            return;
        }
        let n = gi(c, "piloto_intentos") + 1;
        c["piloto_intentos"] = json!(n);
        if n >= MAX_INTENTOS {
            c["status"] = json!("pendiente_revision"); // deja de insistir y avisa
            err += "; pasa a Por revisar";
        }
    });
    note(format!("No se pudo subir «{}»: {err}", cut(&title, 50)));
}

/// Mira cómo terminó la última tarea lanzada por el piloto.
fn close_job() {
    let st = load_state();
    if !gb(&st, "tarea") {
        return;
    }
    let (since, job) = (gs(&st["tarea"], "inicio"), gs(&st["tarea"], "trabajo"));
    let new: Vec<Value> = load_queue().into_iter().filter(|c| gs(c, "created_at") >= since).collect();
    let mut dropped = None;
    edit(|st| {
        let mut jobs = arr(st, "trabajos").to_vec();
        jobs.retain_mut(|j| {
            if job.is_empty() || gs(j, "id") != job {
                return true;
            }
            let n = gi(j, "intentos") + 1;
            j["intentos"] = json!(n);
            if new.is_empty() && n >= MAX_INTENTOS {
                dropped = Some(gs(j, "streamer"));
            }
            new.is_empty() && n < MAX_INTENTOS
        });
        let fails = if new.is_empty() { gi(st, "fallos_seguidos") + 1 } else { 0 };
        // Sin contenido nuevo o con fallo: espera antes de volver a buscar
        let pause = Duration::minutes(if fails < 3 { 10 } else { 60 });
        let until = if new.is_empty() { iso(Local::now() + pause) } else { String::new() };
        publisher::merge(st, &json!({"tarea": null, "trabajos": jobs, "fallos_seguidos": fails, "no_buscar_antes": until}));
    });
    if let Some(name) = dropped {
        note(format!("Descarté «{name}» tras {MAX_INTENTOS} intentos sin clips."));
    }
    if let Some(c) = new.first() {
        note(format!("Listo: {} clip(s) nuevos de {}.", new.len(), gs(c, "streamer_name")));
    }
}

fn free_gb() -> Option<f64> {
    let o = run(&mut args("df", &sv!["-kP", ps(&ROOT)]), None, 10).ok()?;
    let kb: f64 = o.text().lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb * 1024.0 / 1e9)
}

fn next_job(queue: &[Value], now: DateTime<Local>) {
    let st = load_state();
    if let Some(d) = parse_dt(&gs(&st, "no_buscar_antes")).filter(|d| now < *d) {
        return note(format!("Sin contenido nuevo; vuelvo a buscar a las {}.", clock(d)));
    }
    if let Some(gb) = free_gb().filter(|g| *g < MIN_LIBRE_GB) {
        return note(format!("Poco espacio en disco ({gb:.0} GB libres); no descargo más hasta que liberes."));
    }
    let mut body = json!({"piloto": true});
    let (name, id) = if let Some(job) = arr(&st, "trabajos").first() {
        let id = gsd(job, "id", &now.format("%Y%m%d%H%M%S").to_string());
        for k in ["mode", "file", "url", "streamer", "campaign"] {
            if gb(job, k) {
                body[k] = job[k].clone();
            }
        }
        (gsd(job, "streamer", "Trabajo"), id)
    } else {
        let review = queue.iter().filter(|c| gs(c, "status") == "pendiente_revision" && !gb(c, "campaign") && !gb(c, "solo_volumen")).count();
        if review >= MAX_POR_REVISAR {
            return note(format!("Hay {review} clips por revisar; espero antes de crear más."));
        }
        if !load_streamers().iter().any(|s| gb(s, "enabled")) {
            return note("No hay streamers activos; activa alguno en el panel.");
        }
        body["mode"] = json!("auto");
        ("el contenido más reciente".to_string(), String::new())
    };
    edit(|st| {
        if let Some(j) = st["trabajos"].get_mut(0).filter(|_| !id.is_empty()) {
            j["id"] = json!(id);
        }
        st["tarea"] = json!({"trabajo": id, "inicio": iso(now)});
    });
    match panel::launch(&body) {
        Ok(_) => note(format!("Arranqué: {name}.")),
        Err(e) => note(format!("No pude arrancar {name}: {e}")),
    }
}

pub fn summary() -> Value {
    let st = load_state();
    let q = load_queue();
    let count = |status: &str, camp: bool| q.iter().filter(|c| gs(c, "status") == status && gb(c, "campaign") == camp).count();
    let hist = arr(&st, "historial");
    let jobs: Vec<String> = arr(&st, "trabajos").iter().map(|j| gsd(j, "streamer", &gsd(j, "url", &gs(j, "file")))).collect();
    json!({
        "activo": st["activo"], "estado": st["estado"], "ultima_revision": st["ultima_revision"],
        "separacion_min": st["separacion_min"], "max_dia": st["max_dia"],
        "usar_horas_pico": gb(&st, "usar_horas_pico"), "horas_pico": peak_hours(&st),
        "subidas_24h": recent(&st).len(),
        "en_espera": count("aprobado", false),
        "campana_por_revisar": count("pendiente_revision", true),
        "trabajos": jobs,
        "streamers_activos": load_streamers().iter().filter(|s| gb(s, "enabled")).count(),
        "reparto": publisher::load_reparto()["activo"],
        "historial": &hist[..hist.len().min(12)],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ahorra_solo_con_reserva() {
        assert!(slow_ok(None, false) && slow_ok(Some(120), false) && slow_ok(Some(80), true));
        assert!(!slow_ok(Some(80), false) && !slow_ok(Some(60), true) && !slow_ok(Some(0), true));
    }

    #[test]
    fn arranca_antes_de_quedarse_sin_clips() {
        assert!(!start_early(6, 30) && start_early(5, 30) && start_early(1, 60));
    }
}
