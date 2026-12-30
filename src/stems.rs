//! Makes the audio tracks of a clip independent, so that every volume slider changes what you hear.
//!
//! A clip can hold the same sound more than once: "System Audio" already contains the voice chat that also has
//! its own track, two tracks can record the same device, and OBS writes a mix next to its sources. The sum of
//! such tracks is a comb filter (the copies are some samples to some ms apart), and one slider cannot mute a
//! sound that the other tracks still play.
//!
//! `split` finds the copies by their content, so it works for every existing file. It takes each contained track
//! out of the track around it. After that the sum of all tracks is exactly the outermost tracks alone, and each
//! gain changes one sound.

use crate::audio::MAX_PARTS;
use std::sync::atomic::{AtomicBool, Ordering};

/// Interleaved stereo samples at 48 kHz.
pub type Pcm = Option<Vec<f32>>;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Stems {
    /// The track that plays the sound of this one: itself, or the first track with the same content.
    pub same: [usize; MAX_PARTS],
    /// Nothing is left of this track without the tracks inside it: it was only a mix of them.
    pub only_mix: [bool; MAX_PARTS],
}

impl Default for Stems {
    fn default() -> Self {
        Stems { same: std::array::from_fn(|i| i), only_mix: [false; MAX_PARTS] }
    }
}

/// Size of the transform that searches a copy. One block is half of it, so a copy can be up to `REACH` samples away.
const N: usize = 1 << 16;
const BLOCK: usize = N / 2;
const REACH: usize = N / 4;
/// Blocks that decide whether one track contains another.
const PROBES: usize = 6;
/// Highest number of blocks in which an offset is followed. In longer clips a block stands for its neighbours.
const FOLLOW: usize = 400;
const QUIET: f32 = 1e-6; // -60 dBFS
/// The part of a track that lossy audio coding can change (-12 dB).
const CODING: f32 = 0.06;

type C = (f32, f32);

struct Fft {
    n: usize,
    w: Vec<C>,
}

impl Fft {
    fn new(n: usize) -> Self {
        let w = (0..n / 2).map(|k| (-std::f64::consts::TAU * k as f64 / n as f64).sin_cos()).map(|(s, c)| (c as f32, s as f32)).collect();
        Fft { n, w }
    }

    fn run(&self, x: &mut [C]) {
        let n = self.n;
        let shift = usize::BITS - n.trailing_zeros();
        for i in 0..n {
            let j = i.reverse_bits() >> shift;
            if i < j {
                x.swap(i, j);
            }
        }
        let mut half = 1;
        while half < n {
            let step = n / 2 / half;
            for part in x.chunks_exact_mut(half * 2) {
                let (a, b) = part.split_at_mut(half);
                for (k, (a, b)) in a.iter_mut().zip(b).enumerate() {
                    let w = self.w[k * step];
                    let t = (b.0 * w.0 - b.1 * w.1, b.0 * w.1 + b.1 * w.0);
                    *b = (a.0 - t.0, a.1 - t.1);
                    *a = (a.0 + t.0, a.1 + t.1);
                }
            }
            half *= 2;
        }
    }

    /// The inverse, not divided by `n`.
    fn back(&self, x: &mut [C]) {
        self.run(x);
        x[1..].reverse();
    }
}

/// The spectra of two real signals that went through one transform as `a + i b`.
fn pair(x: &[C], k: usize) -> (C, C) {
    let (p, q) = (x[k], x[(x.len() - k) % x.len()]);
    (((p.0 + q.0) / 2.0, (p.1 - q.1) / 2.0), ((p.1 + q.1) / 2.0, (q.0 - p.0) / 2.0))
}

fn mono(v: &[f32], at: i64) -> f32 {
    if at < 0 { return 0.0; }
    let i = at as usize * 2;
    if i + 1 < v.len() { (v[i] + v[i + 1]) * 0.5 } else { 0.0 }
}

fn power(v: &[f32], block: usize) -> f32 {
    let a = (block * BLOCK * 2).min(v.len());
    let p = &v[a..(a + BLOCK * 2).min(v.len())];
    p.iter().map(|x| x * x).sum::<f32>() / (BLOCK * 2) as f32
}

/// How `inner` sits in `outer` around one block: the whitened correlation finds the offset, whatever else plays.
struct Look {
    lag: i64,
    peak: f32,
    cross: Vec<C>,
    inner: Vec<f32>,
    outer: Vec<f32>,
}

fn look(fft: &Fft, outer: &[f32], inner: &[f32], block: usize) -> Look {
    let from = (block * BLOCK) as i64;
    let mut x: Vec<C> = (0..N as i64).map(|i| {
        let j = i - REACH as i64;
        (mono(outer, from + j), if (0..BLOCK as i64).contains(&j) { mono(inner, from + j) } else { 0.0 })
    }).collect();
    fft.run(&mut x);
    // 60 Hz to 8 kHz: what every codec keeps
    let (lo, hi) = (60 * N / 48000, 8000 * N / 48000);
    let (mut cross, mut pi, mut po) = (vec![(0.0, 0.0); hi], vec![0.0; hi], vec![0.0; hi]);
    let mut y = vec![(0.0f32, 0.0f32); N];
    for k in lo..hi {
        let (o, i) = pair(&x, k);
        cross[k] = (o.0 * i.0 + o.1 * i.1, o.1 * i.0 - o.0 * i.1);
        (pi[k], po[k]) = (i.0 * i.0 + i.1 * i.1, o.0 * o.0 + o.1 * o.1);
        let len = cross[k].0.hypot(cross[k].1);
        if len > 0.0 { y[k] = (cross[k].0 / len, cross[k].1 / len); }
    }
    fft.back(&mut y);
    let (mut lag, mut peak) = (0i64, 0.0f32);
    for l in -(REACH as i64)..=REACH as i64 {
        let v = y[l.rem_euclid(N as i64) as usize].0;
        if v > peak { (lag, peak) = (l, v); }
    }
    Look { lag, peak: peak / (hi - lo) as f32, cross, inner: pi, outer: po }
}

/// A chance peak of unrelated sound stays below 0.05.
const PEAK: f32 = 0.08;

/// Is `inner`, as it is, a part of `outer`? Its offset and level there.
fn inside(fft: &Fft, outer: &[f32], inner: &[f32], stop: &AtomicBool) -> Option<(i64, f32)> {
    let blocks = inner.len().div_ceil(BLOCK * 2);
    let mut loud: Vec<(f32, usize)> = (0..blocks).map(|b| (power(inner, b), b)).filter(|p| p.0 > QUIET).collect();
    loud.sort_by(|a, b| b.0.total_cmp(&a.0));
    loud.truncate(PROBES);
    let mut looks = vec![];
    for &(_, b) in &loud {
        if stop.load(Ordering::Relaxed) { return None; }
        looks.push(look(fft, outer, inner, b));
    }
    looks.retain(|l| l.peak > PEAK);
    if looks.len() * 2 < loud.len() || (looks.len() < 2 && loud.len() > 1) { return None; }
    let lag = looks.iter().map(|l| l.lag).max_by_key(|&a| looks.iter().filter(|l| (l.lag - a).abs() <= 1).count())?;

    // The level of the copy between two frequencies, the power of the inner track there, and the error of the level
    let measure = |looks: &[Look], low: f32, high: f32| {
        let (mut re, mut pi, mut po, mut n) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for l in looks {
            for k in (low as usize * N / 48000)..(high as usize * N / 48000).min(l.cross.len()) {
                let (s, c) = (std::f64::consts::TAU * k as f64 * l.lag as f64 / N as f64).sin_cos();
                re += l.cross[k].0 as f64 * c - l.cross[k].1 as f64 * s;
                pi += l.inner[k] as f64;
                po += l.outer[k] as f64;
                n += 1.0;
            }
        }
        let g = re / pi.max(1e-30);
        (g, pi, ((po / pi.max(1e-30) - g * g).max(0.0) / n).sqrt())
    };
    let (level, all, _) = measure(&looks, 100.0, 7000.0);
    if !(0.03..=8.0).contains(&level) { return None; }
    // A copy has the same level in all bands: speakers that a microphone hears, or an equalizer, do not.
    // And at all times: the share that one sound has in a mix with others changes.
    let odd = |v: &[(f64, f64, f64)]| v.iter().filter(|b| b.1 > all * 1e-4 && (b.0 - level).abs() > level * 0.2 + 4.0 * b.2).count();
    let bands: Vec<_> = (0..9).map(|i| 100.0 * 1.6f32.powi(i)).map(|low| measure(&looks, low, low * 1.6)).collect();
    let times: Vec<_> = looks.chunks(1).map(|l| measure(l, 100.0, 7000.0)).collect();
    if odd(&bands) > 0 || odd(&times) > 1 { return None; }

    // Where the inner track is loud, the outer one cannot be much quieter
    let (mut heard, mut missing) = (0.0f32, 0.0f32);
    for b in 0..blocks {
        let want = power(inner, b) * (level * level) as f32;
        if want < QUIET { continue; }
        heard += 1.0;
        if power(outer, b) + if b > 0 { power(outer, b - 1) } else { 0.0 } + power(outer, b + 1) < want * 0.4 { missing += 1.0; }
    }
    (missing <= heard * 0.1).then_some((lag, level as f32))
}

/// `inner` at the place and level it has in `outer`. Follows the offset, a recording can jump.
fn placed(fft: &Fft, outer: &[f32], inner: &[f32], (lag, level): (i64, f32), stop: &AtomicBool) -> Vec<f32> {
    let blocks = outer.len().div_ceil(BLOCK * 2);
    let step = blocks.div_ceil(FOLLOW).max(1);
    let lags: Vec<Option<i64>> = in_parallel(blocks.div_ceil(step), |i| {
        let b = i * step;
        if stop.load(Ordering::Relaxed) || power(inner, b) < QUIET { return None; }
        let l = look(fft, outer, inner, b);
        (l.peak > PEAK * 1.5).then_some(l.lag)
    });
    let mut out = vec![0.0f32; outer.len()];
    let mut now = lags.iter().flatten().copied().find(|l| (l - lag).abs() <= 1).unwrap_or(lag);
    if let Some(first) = lags.iter().flatten().next() {
        if lags.iter().flatten().take(2).all(|l| l == first) { now = *first; }
    }
    const FADE: usize = 512;
    for b in 0..blocks {
        let before = now;
        if b % step == 0 {
            // A new offset must hold for the next loud block too, one odd block is not a jump
            let mut next = lags[b / step..].iter().flatten();
            if let Some(&l) = next.next() {
                if lags[b / step] == Some(l) && l != now && next.next().is_none_or(|n| *n == l) { now = l; }
            }
        }
        for i in b * BLOCK..((b + 1) * BLOCK).min(outer.len() / 2) {
            let get = |lag: i64, c: usize| {
                let p = i as i64 - lag;
                if p >= 0 && (p as usize) * 2 + 1 < inner.len() { inner[p as usize * 2 + c] } else { 0.0 }
            };
            let f = if before == now { 1.0 } else { ((i - b * BLOCK) as f32 / FADE as f32).min(1.0) };
            for c in 0..2 {
                out[i * 2 + c] = level * if f < 1.0 { get(before, c) * (1.0 - f) + get(now, c) * f } else { get(now, c) };
            }
        }
    }
    out
}

/// `rest` still has the coding errors of `voice`, which was taken out of it. They go back to `voice`,
/// so a muted track is really quiet. `rest + voice` stays the same.
fn settle(rest: &mut [f32], voice: &mut [f32], stop: &AtomicBool) {
    const M: usize = 2048;
    let fft = Fft::new(M);
    let win: Vec<f32> = (0..M).map(|i| ((i as f32 + 0.5) * std::f32::consts::PI / M as f32).sin()).collect();
    let len = rest.len() / 2;
    let hops = len / (M / 2) + 2;
    const RUN: usize = 128;
    let old: &[f32] = rest;
    let v: &[f32] = voice;
    let parts: Vec<Vec<f32>> = in_parallel(hops.div_ceil(RUN), |r| {
        let mut out = vec![0.0f32; (RUN + 1) * M];
        let (mut x, mut y) = (vec![(0.0f32, 0.0f32); M], vec![(0.0f32, 0.0f32); M]);
        for h in 0..RUN.min(hops - r * RUN) {
            if stop.load(Ordering::Relaxed) { break; }
            let at = (r * RUN + h) as i64 * (M / 2) as i64 - (M / 2) as i64;
            let get = |d: &[f32], i: usize| {
                let p = at + i as i64;
                if p >= 0 && (p as usize) < len { (d[p as usize * 2] * win[i], d[p as usize * 2 + 1] * win[i]) } else { (0.0, 0.0) }
            };
            for i in 0..M { (x[i], y[i]) = (get(old, i), get(v, i)); }
            fft.run(&mut x);
            fft.run(&mut y);
            // Power of both channels in bin k, over its neighbours
            let near = |d: &[C], k: usize| {
                let k = k.min(M - k);
                (k.saturating_sub(2)..=(k + 2).min(M / 2)).map(|j| { let (p, q) = (d[j], d[(M - j) % M]); p.0 * p.0 + p.1 * p.1 + q.0 * q.0 + q.1 * q.1 }).sum::<f32>()
            };
            let gains: Vec<f32> = (0..=M / 2).map(|k| {
                let (a, b) = (near(&x, k), near(&y, k));
                if a <= 0.0 { 0.0 } else { ((a - b * CODING * 2.0) / a).clamp(0.0, 1.0) }
            }).collect();
            for (k, z) in x.iter_mut().enumerate() {
                let g = gains[k.min(M - k)] / M as f32;
                *z = (z.0 * g, z.1 * g);
            }
            fft.back(&mut x);
            for i in 0..M {
                out[(h * M / 2 + i) * 2] += x[i].0 * win[i];
                out[(h * M / 2 + i) * 2 + 1] += x[i].1 * win[i];
            }
        }
        out
    });
    let mut new = vec![0.0f32; rest.len()];
    for (r, p) in parts.iter().enumerate() {
        let at = (r * RUN * (M / 2)) as i64 - (M / 2) as i64;
        for (i, s) in p.chunks_exact(2).enumerate() {
            let q = at + i as i64;
            if q >= 0 && (q as usize) < len {
                new[q as usize * 2] += s[0];
                new[q as usize * 2 + 1] += s[1];
            }
        }
    }
    for ((r, v), n) in rest.iter_mut().zip(voice).zip(new) {
        *v += *r - n;
        *r = n;
    }
}

fn powers(v: &[f32]) -> Vec<f32> {
    (0..v.len().div_ceil(BLOCK * 2)).map(|b| power(v, b)).collect()
}

/// Is the rest nothing but coding errors of the whole? Both are the powers of the blocks.
fn nothing_left(whole: &[f32], rest: &[f32]) -> bool {
    let loud: Vec<bool> = whole.iter().zip(rest).filter(|(w, _)| **w >= QUIET).map(|(w, r)| *r > w * CODING).collect();
    !loud.is_empty() && loud.iter().filter(|x| **x).count() as f32 <= loud.len() as f32 * 0.05
}

/// `f(0) .. f(n - 1)` on a few threads.
pub fn in_parallel<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let threads = std::thread::available_parallelism().map_or(2, |x| x.get()).min(4).min(n.max(1));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut all: Vec<(usize, T)> = std::thread::scope(|s| {
        let work: Vec<_> = (0..threads).map(|_| s.spawn(|| {
            let mut v = vec![];
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n { return v; }
                v.push((i, f(i)));
            }
        })).collect();
        work.into_iter().flat_map(|w| w.join().unwrap()).collect()
    });
    all.sort_by_key(|x| x.0);
    all.into_iter().map(|x| x.1).collect()
}

/// Make the tracks independent. The sum of all tracks at the same gain is then the sound without copies.
pub fn split(parts: &mut [Pcm; MAX_PARTS], stop: &AtomicBool) -> Stems {
    let mut res = Stems::default();
    let has: Vec<usize> = (0..MAX_PARTS).filter(|&i| parts[i].as_ref().is_some_and(|p| p.iter().any(|x| x.abs() > 1e-3))).collect();
    if has.len() < 2 { return res; }
    let fft = Fft::new(N);
    let pairs: Vec<(usize, usize)> = has.iter().flat_map(|&o| has.iter().map(move |&i| (o, i))).filter(|(o, i)| o != i).collect();
    let found = in_parallel(pairs.len(), |n| {
        let (o, i) = pairs[n];
        inside(&fft, parts[o].as_ref().unwrap(), parts[i].as_ref().unwrap(), stop)
    });
    let mut fits: [[Option<(i64, f32)>; MAX_PARTS]; MAX_PARTS] = Default::default(); // [outer][inner]
    for (&(o, i), f) in pairs.iter().zip(found) { fits[o][i] = f; }

    // 1. Each contains the other: a copy, or one of them has a little more
    for (n, &a) in has.iter().enumerate() {
        for &b in &has[n + 1..] {
            if res.same[a] != a || res.same[b] != b { continue; }
            let (Some(fab), Some(fba)) = (fits[a][b], fits[b][a]) else { continue };
            let (pa, pb) = (parts[a].as_ref().unwrap(), parts[b].as_ref().unwrap());
            let v = placed(&fft, pa, pb, fab, stop);
            let rest: Vec<f32> = pa.iter().zip(&v).map(|(x, y)| x - y).collect();
            if nothing_left(&powers(pa), &powers(&rest)) {
                res.same[b] = a;
            } else if fab.1.ln().abs() <= fba.1.ln().abs() {
                // Two steady sounds with the same spectrum leave this open. A copy mostly keeps its level.
                fits[b][a] = None;
            } else {
                fits[a][b] = None;
            }
        }
    }
    let lead: Vec<usize> = has.iter().copied().filter(|&i| res.same[i] == i).collect();
    for &i in &has {
        if res.same[i] != i { parts[i].as_mut().unwrap().fill(0.0); }
    }

    // 2. Take each contained track out of the tracks directly around it, from the outside to the inside.
    // It moves to the place and level it has in the first of them, so the sum there does not change.
    let holds = |o: usize, i: usize| fits[o][i].is_some();
    let mut order = lead.clone();
    order.sort_by_key(|&i| lead.iter().filter(|&&o| o != i && holds(o, i)).count());
    let orig_parts: [Pcm; MAX_PARTS] = if order.iter().any(|&i| lead.iter().any(|&o| o != i && holds(o, i))) {
        parts.clone()
    } else {
        Default::default()
    };
    let mut moved = [(0i64, 1.0f32); MAX_PARTS];
    let mut inner_count = [0usize; MAX_PARTS];
    let before: Vec<Vec<f32>> = parts.iter().map(|p| p.as_ref().map_or(vec![], |p| powers(p))).collect();
    for (n, &i) in order.iter().enumerate() {
        let around: Vec<usize> = order[..n].iter().copied().filter(|&o| holds(o, i)).collect();
        let direct: Vec<usize> = around.iter().copied().filter(|&o| !around.iter().any(|&m| m != o && holds(o, m))).collect();
        if direct.is_empty() { continue; }
        let inner = parts[i].take().unwrap();
        for (k, &o) in direct.iter().enumerate() {
            let (lag, level) = fits[o][i].unwrap();
            let fit = (lag + moved[o].0, level * moved[o].1);
            inner_count[o] += 1;
            let rest = parts[o].as_mut().unwrap();
            let mut v = placed(&fft, rest, &inner, fit, stop);
            for (r, x) in rest.iter_mut().zip(&v) { *r -= x; }
            settle(rest, &mut v, stop);
            if k == 0 { (parts[i], moved[i]) = (Some(v), fit); }
        }
    }
    for &o in &lead {
        res.only_mix[o] = inner_count[o] >= 2 && nothing_left(&before[o], &powers(parts[o].as_ref().unwrap()));
    }
    // When every outer track is purely a redundant mix (e.g. OBS/GSR "All Mixed" = Games + Discord + Media + Mic)
    // and no partial outer needs spectral subtraction, preserve the pristine, untouched isolated tracks so
    // voices never pick up STFT `settle()` artifacts or artificial lag shifts, and drop the redundant mix residual.
    let any_only_mix = lead.iter().any(|&o| res.only_mix[o]);
    let any_partial_outer = lead.iter().any(|&o| inner_count[o] > 0 && !res.only_mix[o]);
    if any_only_mix && !any_partial_outer {
        for &i in &lead {
            if res.only_mix[i] {
                if let Some(p) = parts[i].as_mut() {
                    p.fill(0.0);
                }
            } else if orig_parts[i].is_some() {
                parts[i] = orig_parts[i].clone();
            }
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: usize = 48000;

    /// Speech-like noise: pink, with pauses. `seed` makes independent sounds.
    fn sound(seed: u32, secs: usize, on: impl Fn(usize) -> f32) -> Vec<f32> {
        let mut r = seed.wrapping_mul(2654435761) | 1;
        let mut slow = [0.0f32; 2];
        (0..secs * RATE * 2).map(|i| {
            r ^= r << 13;
            r ^= r >> 17;
            r ^= r << 5;
            let x = r as f32 / u32::MAX as f32 - 0.5;
            slow[i % 2] = slow[i % 2] * 0.9 + x * 0.2;
            slow[i % 2] * on(i / 2)
        }).collect()
    }

    /// `v` later by `lag` samples, with the small errors of a codec.
    fn late(v: &[f32], lag: usize, level: f32, seed: u32) -> Vec<f32> {
        let noise = sound(seed, v.len() / RATE / 2, |_| 0.06);
        (0..v.len()).map(|i| if i >= lag * 2 { v[i - lag * 2] * (level + noise[i]) } else { 0.0 }).collect()
    }

    fn add(a: &[f32], b: &[f32]) -> Vec<f32> {
        a.iter().zip(b).map(|(x, y)| x + y).collect()
    }

    fn db(a: &[f32]) -> f32 {
        10.0 * (a.iter().map(|x| x * x).sum::<f32>() / a.len() as f32 + 1e-12).log10()
    }

    fn run(list: Vec<Vec<f32>>) -> (Vec<Vec<f32>>, Stems) {
        let mut p: [Pcm; MAX_PARTS] = Default::default();
        for (d, s) in p.iter_mut().zip(list) { *d = Some(s); }
        let s = split(&mut p, &AtomicBool::new(false));
        (p.into_iter().flatten().collect(), s)
    }

    /// The layout of the bug report: the system sound has the voice in it and is recorded three times.
    #[test]
    fn copies_and_contained_tracks_become_independent() {
        let game = sound(1, 12, |i| if i % (RATE * 5) < RATE * 3 { 0.7 } else { 0.2 });
        let voice = sound(2, 12, |i| if i % (RATE * 2) < RATE { 0.6 } else { 0.0 });
        let mic = sound(3, 12, |_| 0.4);
        let system = add(&game, &late(&voice, 900, 0.8, 9));
        let (p, s) = run(vec![system.clone(), voice.clone(), mic.clone(), late(&system, 1, 1.0, 5), late(&system, 700, 1.0, 6)]);
        assert_eq!(s.same, [0, 1, 2, 0, 0, 5]);
        assert_eq!(s.only_mix, [false; MAX_PARTS]);
        assert!(p[3].iter().chain(&p[4]).all(|x| *x == 0.0));
        assert!(p[2] == mic);
        // All sliders at 100%: exactly the system sound and the microphone, no comb filter
        let all = add(&p[0], &p[1]);
        assert!(all.iter().zip(&system).all(|(a, b)| (a - b).abs() < 1e-5));
        // Voice off: only the game. Everything but the voice off: only the voice, at its place in the system sound
        let left = db(&add(&p[0], &game.iter().map(|x| -x).collect::<Vec<_>>()));
        assert!(left < db(&voice) - 15.0, "{left} {}", db(&voice));
        let want = late(&voice, 900, -0.8, 9);
        assert!(db(&add(&p[1], &want)) < db(&voice) - 12.0);
    }

    #[test]
    fn a_mix_next_to_its_sources_and_nested_tracks() {
        let (a, b, c) = (sound(1, 10, |_| 0.5), sound(2, 10, |i| if i % RATE < RATE / 2 { 0.5 } else { 0.0 }), sound(3, 10, |_| 0.4));
        // c is in b's sink, b's sink is in the mix
        let sink = add(&b, &late(&c, 300, 1.0, 7));
        let mix = add(&a, &late(&sink, 500, 1.0, 8));
        let (p, s) = run(vec![mix.clone(), a, sink, c.clone()]);
        assert_eq!(s.same, [0, 1, 2, 3, 4, 5]);
        assert_eq!(s.only_mix, [true, false, false, false, false, false]);
        let all = add(&add(&p[0], &p[1]), &add(&p[2], &p[3]));
        assert!(all.iter().zip(&mix).all(|(x, y)| (x - y).abs() < 1e-5));
        assert!(db(&add(&p[3], &late(&c, 800, -1.0, 9))) < db(&c) - 12.0);
    }

    #[test]
    fn independent_tracks_and_a_room_microphone_stay_as_they_are() {
        let game = sound(1, 10, |_| 0.6);
        // The microphone hears the speakers: quieter, dull, with echoes, under a voice
        let mut room = vec![0.0f32; game.len()];
        for i in 4000..game.len() {
            room[i] = 0.7 * room[i - 2] + 0.05 * game[i - 1000] + 0.04 * game[i - 1874] - 0.03 * game[i - 3990];
        }
        let mic = add(&sound(2, 10, |i| if i % RATE < RATE / 3 { 0.4 } else { 0.0 }), &room);
        let list = vec![game, mic, sound(4, 10, |_| 0.3), vec![0.0; 100]];
        let (p, s) = run(list.clone());
        assert_eq!(s, Stems::default());
        assert!(p == list);
        assert_eq!(run(vec![]).1, Stems::default());
    }

    /// The offset of a copy changes when the recorder has to resync.
    #[test]
    fn an_offset_that_jumps_is_followed() {
        let voice = sound(2, 14, |_| 0.5);
        let game = sound(1, 14, |_| 0.3);
        let half = voice.len() / 2;
        let mut inside = late(&voice, 100, 1.0, 5);
        inside[half..].copy_from_slice(&late(&voice, 1300, 1.0, 5)[half..]);
        let (p, _) = run(vec![add(&game, &inside), voice.clone()]);
        let left = add(&p[0], &game.iter().map(|x| -x).collect::<Vec<_>>());
        for part in [&left[..half - RATE * 2], &left[half + RATE * 2..]] {
            assert!(db(part) < db(&voice) - 12.0, "{}", db(part));
        }
    }
}
