//! Horas pico para publicar, según las vistas reales del canal.
use crate::config::*;
use crate::util::*;
use chrono::{DateTime, Duration, Local, Timelike};
use serde_json::{Value, json};

pub const DEFAULT_HOURS: [u32; 6] = [12, 13, 18, 19, 20, 21];
const SLOTS: [(&str, &str, usize, usize); 6] = [
    ("00–06", "Madrugada", 0, 6),
    ("06–10", "Mañana", 6, 10),
    ("10–14", "Mediodía", 10, 14),
    ("14–18", "Tarde", 14, 18),
    ("18–21", "Noche pico", 18, 21),
    ("21–24", "Noche", 21, 24),
];

/// Videos de la comunidad o, si no hay, las publicaciones de la cola.
fn known_videos() -> Vec<Value> {
    let cached = read_json(&logs().join("comunidad_cache.json")).map(|c| arr(&c, "videos").to_vec()).unwrap_or_default();
    if !cached.is_empty() {
        return cached;
    }
    load_queue()
        .iter()
        .flat_map(|c| arr(c, "publish_log").to_vec())
        .filter(|l| gb(l, "ok") && gb(l, "at"))
        .map(|l| json!({"published_at": l["at"], "views": 0}))
        .collect()
}

pub fn is_peak(hours: &[u32], now: DateTime<Local>) -> bool {
    hours.is_empty() || hours.contains(&now.hour())
}

pub fn next_peak(hours: &[u32], now: DateTime<Local>) -> DateTime<Local> {
    if is_peak(hours, now) {
        return now;
    }
    let at = |d: DateTime<Local>, h: u32| d.date_naive().and_hms_opt(h, 0, 0).and_then(local).unwrap_or(d);
    match hours.iter().filter(|h| **h > now.hour()).min() {
        Some(h) => at(now, *h),
        None => at(now + Duration::days(1), hours.iter().copied().min().unwrap_or(0)),
    }
}

pub fn analyze(videos: Option<&[Value]>) -> Value {
    let own;
    let items = match videos {
        Some(v) => v,
        None => {
            own = known_videos();
            &own
        }
    };
    let (mut clips, mut views) = ([0i64; 24], [0i64; 24]);
    let mut seen = 0;
    let mut seen_hours = [false; 24];
    for v in items {
        let Some(d) = parse_dt(&gs(v, "published_at")) else { continue };
        let (h, n) = (d.hour() as usize, gi(v, "views"));
        clips[h] += 1;
        views[h] += n;
        if n > 0 {
            seen += 1;
            seen_hours[h] = true;
        }
    }
    let avg = |v: i64, c: i64| if c > 0 { round(v as f64 / c as f64, 1) } else { 0.0 };
    let a: Vec<f64> = (0..24).map(|h| avg(views[h], clips[h])).collect();
    let by_hour: Vec<Value> =
        (0..24).map(|h| json!({"hour": h, "clips": clips[h], "views": views[h], "avg_views": a[h]})).collect();
    let slots: Vec<Value> = SLOTS
        .iter()
        .map(|(key, label, s, e)| {
            let (c, v) = (clips[*s..*e].iter().sum(), views[*s..*e].iter().sum());
            json!({"key": key, "label": label, "start": s, "end": e, "clips": c, "views": v, "avg_views": avg(v, c)})
        })
        .collect();

    let n_hours = seen_hours.iter().filter(|x| **x).count();
    let mut ranked: Vec<usize> = (0..24).filter(|h| clips[*h] > 0).collect();
    ranked.sort_by(|x, y| a[*y].total_cmp(&a[*x]).then(views[*y].cmp(&views[*x])).then(clips[*y].cmp(&clips[*x])));
    let (mut best, source, note): (Vec<u32>, _, _) = if seen >= 15 && n_hours >= 3 {
        let b = ranked.iter().take(6).map(|h| *h as u32).collect();
        (b, "datos_reales", format!("Calculado con tus datos reales ({seen} clips con vistas en {n_hours} horas distintas)."))
    } else if seen > 0 {
        let mut b: Vec<u32> = ranked.iter().filter(|h| views[**h] > 0).take(3).map(|h| *h as u32).collect();
        for h in DEFAULT_HOURS {
            if b.len() < 6 && !b.contains(&h) {
                b.push(h);
            }
        }
        (b, "mixto", format!("Combinado con tus {seen} clip(s) con vistas y franjas pico estándar para Reels/Shorts."))
    } else {
        let note = "Usando franjas pico recomendadas para audiencia hispana (se afinará cuando acumules más vistas).";
        (DEFAULT_HOURS.to_vec(), "recomendado", note.to_string())
    };
    best.sort();
    let now = Local::now();
    let next = next_peak(&best, now);
    let fmt = if next.date_naive() == now.date_naive() { "%H:%M" } else { "mañana %H:%M" };
    json!({
        "source": source, "best_hours": best, "slots": slots, "by_hour": by_hour,
        "is_peak_now": is_peak(&best, now), "next_peak": next.format(fmt).to_string(), "note": note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siguiente_hora_pico() {
        let t = parse_dt("2026-12-26T14:30:00").unwrap();
        assert_eq!(iso(next_peak(&DEFAULT_HOURS, t)), "2026-12-26T18:00:00");
        let t = parse_dt("2026-12-26T22:30:00").unwrap();
        assert_eq!(iso(next_peak(&DEFAULT_HOURS, t)), "2026-12-27T12:00:00");
    }
}
