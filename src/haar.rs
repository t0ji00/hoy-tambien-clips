//! Detector de caras Viola-Jones: lee el mismo clasificador Haar que usa OpenCV.
use crate::config::ROOT;
use crate::re;
use image::GrayImage;
use std::sync::LazyLock;

const WIN: usize = 24;

struct Stump {
    feature: usize,
    threshold: f32,
    left: f32,
    right: f32,
}
type FRect = (usize, usize, usize, usize, f32);
struct Cascade {
    stages: Vec<(f32, Vec<Stump>)>,
    features: Vec<Vec<FRect>>,
}

static CASCADE: LazyLock<Option<Cascade>> = LazyLock::new(|| {
    parse(&std::fs::read_to_string(ROOT.join("marca/modelos/haarcascade_frontalface_default.xml")).ok()?)
});

fn nums(s: &str) -> Vec<f32> {
    s.split_whitespace().filter_map(|x| x.parse().ok()).collect()
}

fn parse(xml: &str) -> Option<Cascade> {
    let (stages_txt, feats_txt) = xml.split_once("<features>")?;
    let mut stages = vec![];
    for part in stages_txt.split("<stageThreshold>").skip(1) {
        let (t, rest) = part.split_once("</stageThreshold>")?;
        let mut stumps = vec![];
        for m in re!(r"(?s)<internalNodes>(.*?)</internalNodes>\s*<leafValues>(.*?)</leafValues>").captures_iter(rest) {
            let (n, l) = (nums(&m[1]), nums(&m[2]));
            stumps.push(Stump { feature: *n.get(2)? as usize, threshold: *n.get(3)?, left: *l.first()?, right: *l.get(1)? });
        }
        stages.push((t.trim().parse::<f32>().ok()? - 1e-5, stumps));
    }
    let features = feats_txt
        .split("<rects>")
        .skip(1)
        .map(|b| {
            let body = b.split("</rects>").next().unwrap_or("");
            re!(r"(?s)<_>(.*?)</_>")
                .captures_iter(body)
                .filter_map(|m| {
                    let v = nums(&m[1]);
                    (v.len() == 5).then(|| (v[0] as usize, v[1] as usize, v[2] as usize, v[3] as usize, v[4]))
                })
                .collect()
        })
        .collect();
    Some(Cascade { stages, features })
}

pub fn available() -> bool {
    CASCADE.is_some()
}

/// Reparte el histograma para que las caras oscuras también se vean.
pub fn equalize(g: &mut GrayImage) {
    let mut h = [0u32; 256];
    g.pixels().for_each(|p| h[p.0[0] as usize] += 1);
    let total = g.width() * g.height();
    let Some(first) = h.iter().position(|c| *c > 0) else { return };
    if h[first] == total {
        return;
    }
    let scale = 255.0 / (total - h[first]) as f32;
    let mut lut = [0u8; 256];
    let mut sum = 0u32;
    for i in first + 1..256 {
        sum += h[i];
        lut[i] = (sum as f32 * scale).round_ties_even().min(255.0) as u8;
    }
    g.pixels_mut().for_each(|p| p.0[0] = lut[p.0[0] as usize]);
}

fn resize(src: &GrayImage, w: usize, h: usize) -> Vec<u8> {
    let (sw, sh) = (src.width() as usize, src.height() as usize);
    let s = src.as_raw();
    let axis = |n: usize, m: usize| -> Vec<(usize, usize, f32)> {
        let k = m as f32 / n as f32;
        (0..n)
            .map(|i| {
                let p = ((i as f32 + 0.5) * k - 0.5).max(0.0);
                let a = (p as usize).min(m - 1);
                (a, (a + 1).min(m - 1), p - a as f32)
            })
            .collect()
    };
    let (xs, ys) = (axis(w, sw), axis(h, sh));
    let mut out = Vec::with_capacity(w * h);
    for (y0, y1, fy) in &ys {
        let (r0, r1) = (&s[y0 * sw..], &s[y1 * sw..]);
        for (x0, x1, fx) in &xs {
            let a = r0[*x0] as f32 * (1.0 - fx) + r0[*x1] as f32 * fx;
            let b = r1[*x0] as f32 * (1.0 - fx) + r1[*x1] as f32 * fx;
            out.push((a * (1.0 - fy) + b * fy).round() as u8);
        }
    }
    out
}

struct Integral {
    w: usize,
    sum: Vec<i32>,
    sq: Vec<f64>,
}

impl Integral {
    fn new(px: &[u8], w: usize, h: usize) -> Self {
        let iw = w + 1;
        let (mut sum, mut sq) = (vec![0i32; iw * (h + 1)], vec![0f64; iw * (h + 1)]);
        for y in 0..h {
            let (mut a, mut b) = (0i32, 0f64);
            for x in 0..w {
                let v = px[y * w + x] as i32;
                a += v;
                b += (v * v) as f64;
                sum[(y + 1) * iw + x + 1] = sum[y * iw + x + 1] + a;
                sq[(y + 1) * iw + x + 1] = sq[y * iw + x + 1] + b;
            }
        }
        Integral { w: iw, sum, sq }
    }
    fn at(&self, x: usize, y: usize, w: usize, h: usize) -> i32 {
        let (a, b) = (y * self.w + x, (y + h) * self.w + x);
        self.sum[b + w] - self.sum[b] - self.sum[a + w] + self.sum[a]
    }
    fn sq_at(&self, x: usize, y: usize, w: usize, h: usize) -> f64 {
        let (a, b) = (y * self.w + x, (y + h) * self.w + x);
        self.sq[b + w] - self.sq[b] - self.sq[a + w] + self.sq[a]
    }
}

/// Etapa en la que se descartó la ventana, o None si parece una cara.
fn rejected_at(c: &Cascade, it: &Integral, x: usize, y: usize) -> Option<usize> {
    let area = ((WIN - 2) * (WIN - 2)) as f64;
    let s = it.at(x + 1, y + 1, WIN - 2, WIN - 2) as f64;
    let nf = area * it.sq_at(x + 1, y + 1, WIN - 2, WIN - 2) - s * s;
    let norm = if nf > 0.0 { (1.0 / nf.sqrt()) as f32 } else { 1.0 };
    for (i, (threshold, stumps)) in c.stages.iter().enumerate() {
        let mut total = 0f32;
        for st in stumps {
            let v: f32 =
                c.features[st.feature].iter().map(|(a, b, w, h, k)| it.at(x + a, y + b, *w, *h) as f32 * k).sum::<f32>() * norm;
            total += if v < st.threshold { st.left } else { st.right };
        }
        if total < *threshold {
            return Some(i);
        }
    }
    None
}

pub type R = (i32, i32, i32, i32);

/// Caras (x, y, ancho, alto) en píxeles.
pub fn detect(img: &GrayImage, factor: f64, min_neighbors: usize, min_size: u32) -> Vec<R> {
    let Some(c) = CASCADE.as_ref() else { return vec![] };
    let (iw, ih) = (img.width() as f64, img.height() as f64);
    let mut hits: Vec<R> = vec![];
    let mut scale = 1.0;
    loop {
        let win = (WIN as f64 * scale).round_ties_even();
        if win > iw || win > ih {
            break;
        }
        if win >= min_size as f64 {
            let (w, h) = ((iw / scale).round_ties_even() as usize, (ih / scale).round_ties_even() as usize);
            if w > WIN && h > WIN {
                let it = Integral::new(&resize(img, w, h), w, h);
                let step = if scale >= 2.0 { 1 } else { 2 };
                for y in (0..=h - WIN).step_by(step) {
                    let mut x = 0;
                    while x <= w - WIN {
                        match rejected_at(c, &it, x, y) {
                            None => {
                                let p = |v: usize| (v as f64 * scale).round_ties_even() as i32;
                                hits.push((p(x), p(y), win as i32, win as i32));
                            }
                            Some(0) => x += step, // descartada en la primera etapa: salta la siguiente
                            _ => {}
                        }
                        x += step;
                    }
                }
            }
        }
        scale *= factor;
    }
    group(&hits, min_neighbors)
}

/// Une detecciones casi iguales y descarta las que tienen pocos vecinos.
fn group(rs: &[R], min: usize) -> Vec<R> {
    const EPS: f64 = 0.2;
    let similar = |a: &R, b: &R| {
        let d = EPS * (a.2.min(b.2) + a.3.min(b.3)) as f64 * 0.5;
        [a.0 - b.0, a.1 - b.1, a.0 + a.2 - b.0 - b.2, a.1 + a.3 - b.1 - b.3].iter().all(|v| v.abs() as f64 <= d)
    };
    let mut parent: Vec<usize> = (0..rs.len()).collect();
    fn root(p: &mut [usize], mut i: usize) -> usize {
        while p[i] != i {
            p[i] = p[p[i]];
            i = p[i];
        }
        i
    }
    for i in 0..rs.len() {
        for j in 0..i {
            if similar(&rs[i], &rs[j]) {
                let (a, b) = (root(&mut parent, i), root(&mut parent, j));
                parent[a] = b;
            }
        }
    }
    let mut sums: std::collections::BTreeMap<usize, (i64, i64, i64, i64, usize)> = Default::default();
    for (i, r) in rs.iter().enumerate() {
        let e = sums.entry(root(&mut parent, i)).or_default();
        *e = (e.0 + r.0 as i64, e.1 + r.1 as i64, e.2 + r.2 as i64, e.3 + r.3 as i64, e.4 + 1);
    }
    let avg: Vec<(R, usize)> = sums
        .values()
        .map(|s| {
            let m = |v: i64| (v as f64 / s.4 as f64).round_ties_even() as i32;
            ((m(s.0), m(s.1), m(s.2), m(s.3)), s.4)
        })
        .collect();
    avg.iter()
        .enumerate()
        .filter(|(i, (a, n1))| {
            *n1 > min
                && !avg.iter().enumerate().any(|(j, (b, n2))| {
                    let (dx, dy) = ((b.2 as f64 * EPS).round() as i32, (b.3 as f64 * EPS).round() as i32);
                    j != *i
                        && *n2 > min
                        && a.0 >= b.0 - dx
                        && a.1 >= b.1 - dy
                        && a.0 + a.2 <= b.0 + b.2 + dx
                        && a.1 + a.3 <= b.1 + b.3 + dy
                        && (*n2 > (*n1).max(3) || *n1 < 3)
                })
        })
        .map(|(_, (r, _))| *r)
        .collect()
}
