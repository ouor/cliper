//! Audio render: the clip's own audio with selected vocal regions removed.
//!
//! `out(t) = orig(t) − (1 − g(t)) · vocals(t)`, where `g` is 1 everywhere except
//! inside mute regions: raised-cosine fades down to the region's floor gain
//! (0 = voice fully removed, or `10^(gain_db/20)` when only attenuating), then
//! back up. With `g = 1` the output is bit-identical to the original; with
//! `g = 0` it is the accompaniment.

use serde::{Deserialize, Serialize};

/// A mute region in clip time.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct MuteSpan {
    pub start: f64,
    pub end: f64,
    pub fade_in: f64,
    pub fade_out: f64,
    /// None = remove completely; Some(db) = attenuate the voice by `db` (≤ 0)
    #[serde(default)]
    pub gain_db: Option<f64>,
}

impl MuteSpan {
    pub fn floor(&self) -> f64 {
        match self.gain_db {
            Some(db) if db < 0.0 => 10f64.powf(db / 20.0),
            Some(_) => 1.0,
            None => 0.0,
        }
    }
}

/// Vocal gain at time `t` (min over overlapping mutes).
pub fn gain_at(t: f64, mutes: &[MuteSpan]) -> f32 {
    let mut g = 1.0f64;
    for m in mutes {
        if t < m.start || t > m.end {
            continue;
        }
        let len = m.end - m.start;
        let (fi, fo) = (m.fade_in.clamp(0.0, len / 2.0), m.fade_out.clamp(0.0, len / 2.0));
        // shape: 1 → 0 → 1 (raised cosine fades inside the region)
        let shape = if fi > 0.0 && t < m.start + fi {
            0.5 * (1.0 + (std::f64::consts::PI * (t - m.start) / fi).cos())
        } else if fo > 0.0 && t > m.end - fo {
            0.5 * (1.0 - (std::f64::consts::PI * (t - (m.end - fo)) / fo).cos())
        } else {
            0.0
        };
        let floor = m.floor();
        g = g.min(floor + (1.0 - floor) * shape);
    }
    g as f32
}

/// Raised-cosine ramp 0→1 over `n` samples, value at `k`.
fn ramp(k: usize, n: usize) -> f32 {
    if n == 0 || k >= n {
        return 1.0;
    }
    (0.5 - 0.5 * (std::f64::consts::PI * k as f64 / n as f64).cos()) as f32
}

/// Renders a song of `n` frames piece by piece (a long one doesn't fit in
/// memory as a whole): frame `k` of the song is source frame `base + k`.
pub struct Renderer {
    rate: f64,
    n: usize,
    base: i64,
    fi: usize,
    fo: usize,
    mutes: Vec<MuteSpan>,
}

impl Renderer {
    /// `mutes` are in source seconds. `fade_in` / `fade_out` (s) shape the very
    /// start / end (min 5 ms against clicks).
    pub fn new(rate: u32, base: i64, n: usize, mutes: &[MuteSpan], fade_in: f64, fade_out: f64) -> Self {
        let rate = rate as f64;
        let frames = |s: f64| ((s.max(0.005) * rate) as usize).min(n / 2);
        let (t0, t1) = (base as f64 / rate, (base + n as i64) as f64 / rate);
        Self {
            rate,
            n,
            base,
            fi: frames(fade_in),
            fo: frames(fade_out),
            // only mutes touching the song matter
            mutes: mutes.iter().copied().filter(|m| m.end > t0 && m.start < t1 && m.floor() < 1.0).collect(),
        }
    }

    /// Song frames from `k0` on, from the same frames of the original and of
    /// the vocals (interleaved stereo; without vocals nothing is muted).
    pub fn chunk(&self, k0: usize, orig: &[f32], vocals: Option<&[f32]>) -> Vec<f32> {
        let mut out = Vec::with_capacity(orig.len());
        for (j, o) in orig.chunks_exact(2).enumerate() {
            let k = k0 + j;
            let g = if self.mutes.is_empty() { 1.0 } else { gain_at((self.base + k as i64) as f64 / self.rate, &self.mutes) };
            let e = ramp(k, self.fi) * ramp((self.n - 1).saturating_sub(k), self.fo);
            for c in 0..2 {
                let v = match vocals {
                    Some(v) if g < 1.0 => o[c] - (1.0 - g) * v[2 * j + c],
                    _ => o[c],
                };
                out.push(v * e);
            }
        }
        out
    }
}

/// The clip audio with mutes applied over its whole length (no fades) — for
/// "processed" stems handed to an editor / DAW.
pub fn render_full(orig: &[f32], vocals: &[f32], rate: u32, mutes: &[MuteSpan]) -> Vec<f32> {
    let frames = orig.len().min(vocals.len()) / 2;
    let mut out = orig[..frames * 2].to_vec();
    let mutes: Vec<MuteSpan> = mutes.iter().copied().filter(|m| m.floor() < 1.0).collect();
    for m in &mutes {
        let a = ((m.start.max(0.0) * rate as f64) as usize).min(frames);
        let b = ((m.end * rate as f64).ceil() as usize).min(frames);
        for i in a..b {
            let g = gain_at(i as f64 / rate as f64, &mutes);
            for c in 0..2 {
                out[2 * i + c] = orig[2 * i + c] - (1.0 - g) * vocals[2 * i + c];
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope() {
        let m = [MuteSpan { start: 1.0, end: 3.0, fade_in: 0.5, fade_out: 0.5, gain_db: None }];
        assert_eq!(gain_at(0.5, &m), 1.0);
        assert!((gain_at(1.0, &m) - 1.0).abs() < 1e-6);
        assert!((gain_at(1.25, &m) - 0.5).abs() < 1e-6);
        assert_eq!(gain_at(2.0, &m), 0.0);
        assert!((gain_at(2.75, &m) - 0.5).abs() < 1e-6);
        assert!((gain_at(3.0, &m) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn suggestion_fades_sit_outside_the_speech() {
        // a talk region [2, 4] becomes a mute [2 − f, 4 + f] (engine), so the
        // voice is fully removed over the whole detected speech
        let f = 0.3;
        let m = [MuteSpan { start: 2.0 - f, end: 4.0 + f, fade_in: f, fade_out: f, gain_db: None }];
        for t in [2.0, 3.0, 4.0] {
            assert!(gain_at(t, &m) < 1e-6, "gain at {t}");
        }
        assert!(gain_at(1.0, &m) == 1.0 && gain_at(5.0, &m) == 1.0);
    }

    #[test]
    fn attenuation_floor() {
        let m = [MuteSpan { start: 1.0, end: 3.0, fade_in: 0.0, fade_out: 0.0, gain_db: Some(-20.0) }];
        assert!((gain_at(2.0, &m) - 0.1).abs() < 1e-6);
        assert_eq!(gain_at(4.0, &m), 1.0);
    }

    #[test]
    fn untouched_is_identity_inside_fades() {
        let orig: Vec<f32> = (0..2000).map(|i| (i as f32 * 0.01).sin()).collect();
        let voc = vec![0.3f32; 2000];
        let out = Renderer::new(100, 0, 1000, &[], 0.0, 0.0).chunk(0, &orig, Some(&voc));
        // with minimal (5 ms → 0 samples at 100 Hz) fades the samples are untouched
        assert_eq!(out, orig);
        let full = render_full(&orig, &voc, 100, &[]);
        assert_eq!(full, orig);
    }

    #[test]
    fn chunks_give_the_same_song_as_one_piece() {
        let orig: Vec<f32> = (0..4000).map(|i| (i as f32 * 0.01).sin()).collect();
        let voc: Vec<f32> = (0..4000).map(|i| (i as f32 * 0.03).cos() * 0.5).collect();
        let m = [MuteSpan { start: 7.0, end: 12.0, fade_in: 1.0, fade_out: 1.0, gain_db: None }];
        let r = Renderer::new(100, 300, 2000, &m, 2.0, 3.0);
        let whole = r.chunk(0, &orig, Some(&voc));
        let mut parts = Vec::new();
        for k in (0..2000).step_by(700) {
            let e = (k + 700).min(2000);
            parts.extend(r.chunk(k, &orig[2 * k..2 * e], Some(&voc[2 * k..2 * e])));
        }
        assert_eq!(whole, parts);
        // source second 9 (song second 6) is fully muted: orig − vocals
        assert!((whole[1200] - (orig[1200] - voc[1200])).abs() < 1e-6);
    }
}
