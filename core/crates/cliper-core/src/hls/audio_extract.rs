//! Audio-only extraction from a resolved VOD — port of `extractor.py`.
//!
//! fMP4: per fragment, read the `moof` (small) and range-fetch only the audio
//! runs listed in its `trun`, skipping video `mdat`; raw AAC is re-wrapped in
//! ADTS. Handles any number of fragments (chzzk: two bands, SOOP: tail block).
//! MPEG-TS: whole segment, demux the audio PID — or, when the platform also
//! offers a progressive MP4 of the same encode (chzzk), range-fetch each
//! segment's AAC frames from that file instead.
//!
//! Output is a lossless ADTS stream plus a per-segment frame index, which pins
//! every segment to an exact sample offset on the audio timeline.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use super::mp4::{self, AudioConfig};
use super::ts;
use crate::http::{Http, NetError};
use crate::progress::{Cancelled, CancellationToken, Progress, ProgressFn};
use crate::source::{Container, Progressive, Source};

#[derive(Debug, thiserror::Error)]
pub enum ExtractError {
    #[error(transparent)]
    Net(#[from] NetError),
    #[error("{0}")]
    Format(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Cancelled(#[from] Cancelled),
}

/// Per-segment placement on the audio timeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SegIndex {
    /// first segment index (in the audio variant's playlist) that was extracted
    pub first_segment: usize,
    /// AAC frames contributed by each extracted segment
    pub frames: Vec<u32>,
    /// EXTINF duration of each extracted segment
    pub durations: Vec<f64>,
    pub samples_per_frame: u32,
    pub sample_rate: u32,
}

impl SegIndex {
    /// Sample offset (on the extracted audio) where segment `first_segment + k` begins.
    pub fn sample_at_segment(&self, k: usize) -> u64 {
        self.frames[..k.min(self.frames.len())].iter().map(|&f| f as u64).sum::<u64>() * self.samples_per_frame as u64
    }
    pub fn total_samples(&self) -> u64 {
        self.sample_at_segment(self.frames.len())
    }
    pub fn duration(&self) -> f64 {
        self.total_samples() as f64 / self.sample_rate as f64
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioResult {
    pub config: AudioConfig,
    pub index: SegIndex,
    pub audio_bytes: u64,
    pub fetched_bytes: u64,
    pub full_source_bytes: u64,
    pub fallback_segments: u32,
    pub elapsed_sec: f64,
}

struct SegOut {
    frames: Vec<Vec<u8>>,
    fetched: u64,
    seg_size: u64,
    tier: usize,
    cfg: AudioConfig,
}

fn fmt_err(e: impl std::fmt::Display) -> ExtractError {
    ExtractError::Format(e.to_string())
}

/// Fetch only the audio runs of one fMP4 segment. Parse anomalies fall back to a
/// full-segment read; network errors propagate so the caller can escalate.
async fn extract_ranged(http: &Http, url: &str, tid: u32, head: u64, warm: bool, retries: u32) -> Result<(Vec<Vec<u8>>, u64, u64), NetError> {
    match extract_ranged_inner(http, url, tid, head, warm, retries).await {
        Ok(Some(r)) => Ok(r),
        Ok(None) => extract_full(http, url, tid, retries).await,
        Err(e) => Err(e),
    }
}

async fn extract_ranged_inner(http: &Http, url: &str, tid: u32, head: u64, warm: bool, retries: u32) -> Result<Option<(Vec<Vec<u8>>, u64, u64)>, NetError> {
    let mut frames = Vec::new();
    let mut fetched = 0u64;
    // HEAD first where the CDN needs it: warms the edge with the full object (see
    // `Http::warm`) and gives the segment size up front. Otherwise the size comes
    // from the first Range response's Content-Range.
    let mut seg_size: Option<u64> = if warm { http.warm(url, retries).await? } else { None };
    let mut base = 0u64;
    for _guard in 0..256 {
        let want_end = match seg_size {
            Some(s) if s > 0 => (base + head).min(s) - 1,
            _ => base + head - 1,
        };
        let (mut win, total) = http.get_range(url, base, want_end, retries).await?;
        fetched += win.len() as u64;
        if total.is_some() {
            seg_size = total;
        }
        let Some(m) = mp4::find_moof(&win) else {
            // after the last fragment: done; no fragment at all: read it whole
            if base == 0 {
                return Ok(None);
            }
            break;
        };
        if m.end() > win.len() {
            if m.size > 16 << 20 {
                return Ok(None);
            }
            if let Some(have) = seg_size.filter(|&s| base + m.end() as u64 > s) {
                return Err(NetError::Truncated { have, need: base + m.end() as u64, url: crate::http::redact(url) });
            }
            // moof truncated → fetch the rest of it
            let (extra, _) = http
                .get_range(url, base + win.len() as u64, base + m.end() as u64 - 1, retries)
                .await?;
            fetched += extra.len() as u64;
            win.extend_from_slice(&extra);
        }
        let Some((runs, mbox)) = mp4::runs_in_moof(&win, m.start, base) else { return Ok(None) };
        if runs.is_empty() {
            return Ok(None);
        }
        if let Some(size) = seg_size
            && let Some(need) = runs.iter().map(|r| r.end()).max().filter(|&e| e > size) {
                return Err(NetError::Truncated { have: size, need, url: crate::http::redact(url) });
            }
        let win_end = base + win.len() as u64;
        for r in runs.iter().filter(|r| r.track_id == tid) {
            let got = if r.start >= base && r.end() <= win_end {
                r.split(&win, base)
            } else if r.nbytes() == 0 {
                Some(Vec::new())
            } else {
                let (ab, _) = http.get_range(url, r.start, r.end() - 1, retries).await?;
                fetched += ab.len() as u64;
                r.split(&ab, r.start)
            };
            match got {
                Some(f) => frames.extend(f),
                None => return Ok(None),
            }
        }
        let frag_end = runs.iter().map(|r| r.end()).max().unwrap_or(base + mbox.end() as u64);
        if seg_size.is_some_and(|s| frag_end >= s) || frag_end <= base {
            break;
        }
        base = frag_end;
    }
    Ok(Some((frames, fetched, seg_size.unwrap_or(fetched))))
}

async fn extract_full(http: &Http, url: &str, tid: u32, retries: u32) -> Result<(Vec<Vec<u8>>, u64, u64), NetError> {
    let (seg, total) = http.get_full(url, retries).await?;
    let frames = mp4::iter_segment_runs(&seg)
        .iter()
        .filter(|r| r.track_id == tid)
        .flat_map(|r| r.split(&seg, 0).unwrap_or_default())
        .collect();
    Ok((frames, seg.len() as u64, total.unwrap_or(seg.len() as u64)))
}

async fn extract_ts(http: &Http, url: &str, retries: u32) -> Result<(Vec<Vec<u8>>, u64, u64), NetError> {
    let (seg, total) = http.get_full(url, retries).await?;
    let frames = ts::extract_audio(&seg);
    Ok((frames, seg.len() as u64, total.unwrap_or(seg.len() as u64)))
}

/// Sample index where each playlist segment's audio begins (`len` = segments + 1)
/// when the AAC comes from the progressive MP4. The TS packager cuts the audio
/// 1/15 s ahead of each EXTINF boundary on the presentation timeline (edit-list
/// priming skipped); this reproduced the TS demux frame for frame on every
/// segment of two chzzk VODs, so a TS segment fallback fits seamlessly.
fn progressive_split(durations: &[f64], skip: u64, sample_rate: u32, total: usize) -> Vec<usize> {
    const LEAD: f64 = 1.0 / 15.0;
    let mut out = vec![0];
    let mut b = 0.0;
    for d in &durations[..durations.len().saturating_sub(1)] {
        b += d;
        let k = (((b - LEAD) * sample_rate as f64 + skip as f64) / 1024.0).ceil().max(0.0) as usize;
        out.push(k.clamp(*out.last().unwrap(), total));
    }
    out.push(total);
    out
}

/// AAC samples `[k0, k1)` of the progressive MP4, ADTS-framed like a TS demux;
/// samples stored back to back come in one Range request.
async fn extract_progressive(http: &Http, pd: &Progressive, k0: usize, k1: usize, retries: u32) -> Result<(Vec<Vec<u8>>, u64, u64), NetError> {
    let s = &pd.audio.samples[k0..k1];
    let mut frames = Vec::with_capacity(s.len());
    let mut fetched = 0u64;
    let mut i = 0;
    while i < s.len() {
        let mut j = i + 1;
        while j < s.len() && s[j].0 == s[j - 1].0 + s[j - 1].1 as u64 {
            j += 1;
        }
        let (a, b) = (s[i].0, s[j - 1].0 + s[j - 1].1 as u64);
        let (buf, _) = http.get_range(&pd.url, a, b - 1, retries).await?;
        fetched += buf.len() as u64;
        if (buf.len() as u64) < b - a {
            return Err(NetError::ShortRead { got: buf.len(), want: (b - a) as usize });
        }
        for &(o, z) in &s[i..j] {
            let p = (o - a) as usize;
            let mut f = pd.audio.config.adts_header(z as usize).to_vec();
            f.extend_from_slice(&buf[p..p + z as usize]);
            frames.push(f);
        }
        i = j;
    }
    // the file bytes this segment spans (video included), for the savings figure
    let next = pd.audio.samples.get(k1).map_or(pd.size, |x| x.0);
    let span = s.first().map_or(0, |x| next.saturating_sub(x.0));
    Ok((frames, fetched, span.max(fetched)))
}

/// One silent AAC access unit (raw, no ADTS header) for `cfg`, encoded by ffmpeg.
fn silent_frame(cfg: &AudioConfig) -> Result<Vec<u8>, ExtractError> {
    let mut c = crate::audio::ffmpeg::command();
    c.args(["-f", "lavfi", "-i", &format!("anullsrc=r={}:cl=mono", cfg.sample_rate())])
        .args(["-t", "0.5", "-ac", &cfg.channels.max(1).to_string(), "-c:a", "aac", "-f", "adts", "pipe:1"]);
    let out = c.stderr(std::process::Stdio::null()).output().map_err(|e| fmt_err(format!("ffmpeg: {e}")))?;
    // take a frame from the middle (the first frames carry encoder priming)
    let mut frames = Vec::new();
    let mut i = 0usize;
    let b = &out.stdout;
    while i + 7 <= b.len() && b[i] == 0xFF && b[i + 1] & 0xF0 == 0xF0 {
        let len = (((b[i + 3] & 3) as usize) << 11) | ((b[i + 4] as usize) << 3) | ((b[i + 5] as usize) >> 5);
        let hdr = if b[i + 1] & 1 == 0 { 9 } else { 7 };
        if len <= hdr || i + len > b.len() {
            break;
        }
        frames.push(b[i + hdr..i + len].to_vec());
        i += len;
    }
    frames.get(frames.len() / 2).cloned().ok_or_else(|| fmt_err("could not encode a silent AAC frame"))
}

/// How long a dropped connection is waited out before the job fails (B-11).
const OFFLINE_LIMIT: Duration = Duration::from_secs(600);
/// First wait; doubles up to a minute.
const OFFLINE_WAIT: Duration = if cfg!(test) { Duration::from_millis(50) } else { Duration::from_secs(5) };

/// Tries for a segment's last copy.
const LAST_TRIES: u32 = if cfg!(test) { 1 } else { 8 };

/// AAC frames a segment of `dur` seconds holds.
fn expected_frames(dur: f64, sample_rate: u32) -> usize {
    (dur * sample_rate as f64 / 1024.0).round() as usize
}

/// Clearly fewer frames than the playlist says: part of the segment is missing
/// (audio and playlist boundaries differ by a few frames at most, B-8 / B-16).
fn too_short(frames: usize, dur: f64, sample_rate: u32) -> bool {
    let want = expected_frames(dur, sample_rate);
    frames + ((sample_rate as usize / 2) / 1024).max(1) < want || (frames == 0 && want > 0)
}

/// Options for [`extract_audio`].
#[derive(Debug, Clone, Default)]
pub struct ExtractOptions {
    /// segment index range `[first, last)`; `None` = whole VOD
    pub segments: Option<(usize, usize)>,
    /// concurrency; `None` = platform default
    pub workers: Option<usize>,
    /// pull audio from the variant closest to this height instead of the
    /// resolver's choice (the primary then becomes a fallback)
    pub variant_height: Option<u32>,
}

/// `src` with `idx` as the audio variant; the old primary becomes the first fallback.
async fn with_audio_variant(src: &Source, idx: usize) -> Result<Source, ExtractError> {
    let playlist = src.variant_playlist(idx).await.map_err(fmt_err)?;
    if !playlist.same_layout(&src.playlist) && playlist.segments.len() != src.playlist.segments.len() {
        return Err(fmt_err("variant segmentation differs from the primary"));
    }
    let init = match &playlist.init_url {
        Some(u) => src.http.get_bytes(u).await?,
        None => Vec::new(),
    };
    let mut out = src.clone();
    let mut fallbacks = vec![crate::source::AudioFallback { playlist: src.playlist.clone(), init: src.init.clone() }];
    fallbacks.extend(src.audio_fallbacks.iter().filter(|f| f.playlist.segments != playlist.segments).cloned());
    out.audio_fallbacks = fallbacks;
    out.playlist = playlist;
    out.init = init;
    out.info.audio_variant = idx;
    Ok(out)
}

/// Extract the audio of `src` into an ADTS file at `out`.
pub async fn extract_audio(
    src: &Source,
    out: &Path,
    opts: &ExtractOptions,
    progress: ProgressFn,
    cancel: CancellationToken,
) -> Result<AudioResult, ExtractError> {
    let t0 = Instant::now();
    let is_ts = src.info.container == Container::Ts;
    let swapped;
    let src = match opts.variant_height {
        Some(h) if src.pick_variant(Some(h)) != src.info.audio_variant => {
            swapped = with_audio_variant(src, src.pick_variant(Some(h))).await?;
            &swapped
        }
        _ => src,
    };
    let pl = &src.playlist;
    let (first, last) = opts.segments.unwrap_or((0, pl.segments.len()));
    let last = last.min(pl.segments.len());
    if first >= last {
        return Err(fmt_err("selected range contains no segments"));
    }

    let pd = src.progressive.as_ref().filter(|_| is_ts);
    let pd_split = pd.map(|p| Arc::new(progressive_split(&pl.durations, p.audio.skip, p.audio.config.sample_rate(), p.audio.samples.len())));
    let (cfg, tid): (AudioConfig, u32) = if let Some(p) = pd {
        (p.audio.config, 0)
    } else if is_ts {
        // TS has no init segment: probe the first segment for the AAC config.
        let (probe, _) = src.http.get_full(&pl.segments[first], 4).await?;
        let frames = ts::extract_audio(&probe);
        let f = frames.first().ok_or_else(|| fmt_err("no AAC stream in first TS segment"))?;
        (ts::adts_config(f), 0)
    } else {
        let tid = mp4::audio_track_id(&src.init).ok_or_else(|| fmt_err("no audio track in init segment"))?;
        (mp4::parse_audio_config(&src.init), tid)
    };

    let n = last - first;
    let workers = opts.workers.unwrap_or(src.default_workers).max(1);
    let fetched_total = Arc::new(AtomicU64::new(0));
    let head = src.head_hint;
    let warm = src.warm_head;

    // (url, track id, ADTS config) per tier: primary first, then fallbacks
    let mut tiers_cfg: Vec<(u32, AudioConfig)> = vec![(tid, cfg)];
    for fb in &src.audio_fallbacks {
        if is_ts {
            tiers_cfg.push((0, cfg));
        } else {
            let Some(t) = mp4::audio_track_id(&fb.init) else { continue };
            tiers_cfg.push((t, mp4::parse_audio_config(&fb.init)));
        }
    }
    let fallbacks_ok: Vec<&crate::source::AudioFallback> = src
        .audio_fallbacks
        .iter()
        .filter(|fb| is_ts || mp4::audio_track_id(&fb.init).is_some())
        .collect();

    let tasks = (first..last).map(|idx| {
        let http = src.http.clone();
        let mut urls = vec![(pl.segments[idx].clone(), tiers_cfg[0])];
        for (k, fb) in fallbacks_ok.iter().enumerate() {
            if let Some(u) = fb.playlist.segments.get(idx) {
                urls.push((u.clone(), tiers_cfg[k + 1]));
            }
        }
        let cancel = cancel.clone();
        let fetched_total = fetched_total.clone();
        let pd_job = pd.cloned().zip(pd_split.clone()).map(|(p, sp)| (p, sp[idx], sp[idx + 1]));
        let dur = pl.durations[idx];
        let progress = progress.clone();
        async move {
            let mut down: Option<(Instant, Duration)> = None;
            loop {
                if cancel.is_cancelled() {
                    return Err(ExtractError::Cancelled(Cancelled));
                }
                let mut last_err = None;
                // what a tier returned although part of it is missing
                let mut partial: Option<SegOut> = None;
                let mut keep = |s: SegOut| {
                    if partial.as_ref().is_none_or(|p| p.frames.len() < s.frames.len()) {
                        partial = Some(s);
                    }
                };
                // progressive MP4 first; on failure the TS segment itself (same split)
                if let Some((p, k0, k1)) = &pd_job {
                    match extract_progressive(&http, p, *k0, *k1, 3).await {
                        Ok((frames, fetched, seg_size)) => {
                            fetched_total.fetch_add(fetched, Ordering::Relaxed);
                            let out = SegOut { frames, fetched, seg_size, tier: 0, cfg };
                            if !too_short(out.frames.len(), dur, cfg.sample_rate()) {
                                return Ok(out);
                            }
                            keep(out);
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
                let tier0 = usize::from(pd_job.is_some());
                // the last copy is read once more when it came back short
                for (tier, (u, (tid, tcfg))) in urls.iter().enumerate().chain(urls.iter().enumerate().next_back()) {
                    // fail fast on a variant with a fallback behind it (a CDN-truncated
                    // copy never heals via retry); full retry budget only on the last.
                    let last = tier + 1 == urls.len();
                    let retries = if last { LAST_TRIES } else { 1 };
                    let r = if is_ts { extract_ts(&http, u, retries).await } else { extract_ranged(&http, u, *tid, head, warm, retries).await };
                    match r {
                        Ok((frames, fetched, seg_size)) => {
                            fetched_total.fetch_add(fetched, Ordering::Relaxed);
                            let out = SegOut { frames, fetched, seg_size, tier: tier + tier0, cfg: *tcfg };
                            if !too_short(out.frames.len(), dur, tcfg.sample_rate()) {
                                return Ok(out);
                            }
                            keep(out);
                        }
                        Err(e) => {
                            last_err = Some(e);
                            if last {
                                break;
                            }
                        }
                    }
                }
                // the network went away: wait for it instead of throwing the
                // whole download away
                if last_err.as_ref().is_some_and(NetError::no_network) {
                    let (since, wait) = down.unwrap_or((Instant::now(), OFFLINE_WAIT));
                    if since.elapsed() < OFFLINE_LIMIT {
                        progress(Progress::note("audio.fetch", "offline_wait", format!("network down; trying again in {:.0} s", wait.as_secs_f64())));
                        down = Some((since, (wait * 2).min(Duration::from_secs(60))));
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                }
                // no copy is complete: the longest one, filled up with silence below
                if let Some(p) = partial {
                    return Ok(p);
                }
                return Err(ExtractError::Net(last_err.expect("a tier ended without a result")));
            }
        }
    });

    let mut stream = futures::stream::iter(tasks).buffered(workers);
    let mut silent_au: Option<Vec<u8>> = None;
    let mut silent_segments = 0u32;
    let mut file = tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::create(out).await?);
    let mut frames_per_seg = Vec::with_capacity(n);
    let (mut audio_bytes, mut fetched_bytes, mut full_bytes, mut fallbacks) = (0u64, 0u64, 0u64, 0u32);
    let mut done = 0u64;
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Err(Cancelled.into()),
            x = stream.next() => x,
        };
        let Some(seg) = next else { break };
        let mut seg = seg?;
        let dur = pl.durations[first + frames_per_seg.len()];
        if too_short(seg.frames.len(), dur, seg.cfg.sample_rate()) {
            // A segment without audio (parse failure, no AAC track, cut short on
            // the CDN) must still take its EXTINF duration on the analysis
            // timeline, or every later time shifts: fill it with silent AAC frames.
            let count = expected_frames(dur, seg.cfg.sample_rate()) - seg.frames.len();
            {
                if silent_au.is_none() {
                    let c = seg.cfg;
                    silent_au = Some(tokio::task::spawn_blocking(move || silent_frame(&c)).await.map_err(|e| fmt_err(e.to_string()))??);
                }
                let au = silent_au.clone().unwrap();
                let au = if is_ts {
                    let mut f = seg.cfg.adts_header(au.len()).to_vec();
                    f.extend_from_slice(&au);
                    f
                } else {
                    au
                };
                seg.frames.extend(std::iter::repeat_n(au, count));
                silent_segments += 1;
            }
        }
        for fr in &seg.frames {
            if is_ts {
                file.write_all(fr).await?;
                audio_bytes += fr.len() as u64;
            } else {
                file.write_all(&seg.cfg.adts_header(fr.len())).await?;
                file.write_all(fr).await?;
                audio_bytes += fr.len() as u64 + 7;
            }
        }
        frames_per_seg.push(seg.frames.len() as u32);
        fetched_bytes += seg.fetched;
        full_bytes += seg.seg_size;
        if seg.tier > 0 {
            fallbacks += 1;
        }
        done += 1;
        progress(Progress {
            bytes: Some(fetched_total.load(Ordering::Relaxed)),
            ..Progress::new("audio.fetch", done, n as u64)
        });
    }
    file.flush().await?;
    if silent_segments > 0 {
        progress(
            Progress::note("audio.fetch", "silent_segments", format!("{silent_segments} segment(s) lacked audio and were filled with silence"))
                .arg("count", silent_segments),
        );
    }
    if fallbacks > 0 {
        progress(Progress::note("audio.fetch", "fallback_segments", format!("{fallbacks} segment(s) recovered via a fallback variant")).arg("count", fallbacks));
    }

    Ok(AudioResult {
        config: cfg,
        index: SegIndex {
            first_segment: first,
            frames: frames_per_seg,
            durations: pl.durations[first..last].to_vec(),
            samples_per_frame: 1024,
            sample_rate: cfg.sample_rate(),
        },
        audio_bytes,
        fetched_bytes,
        full_source_bytes: full_bytes,
        fallback_segments: fallbacks,
        elapsed_sec: t0.elapsed().as_secs_f64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_segments() {
        // 4 s at 48 kHz = 187.5 frames: boundary jitter is fine, half a second isn't
        assert!(!too_short(187, 4.0, 48000) && !too_short(170, 4.0, 48000));
        assert!(too_short(160, 4.0, 48000) && too_short(0, 4.0, 48000) && too_short(0, 0.2, 48000));
        assert!(!too_short(0, 0.0, 48000));
    }

    /// B-11: the network goes away for a while; B-8: one copy lacks its second half.
    #[tokio::test]
    async fn waits_for_the_network_and_fills_a_short_segment() {
        use crate::hls::m3u8::MediaPlaylist;
        let mk = |sec: &str| {
            let mut c = crate::audio::ffmpeg::command();
            c.args(["-f", "lavfi", "-i", "sine=r=48000", "-t", sec, "-c:a", "aac", "-f", "mpegts", "-"]);
            c.output().unwrap().stdout
        };
        let (whole, half) = (mk("4"), mk("2"));
        // a port nobody listens on yet
        let addr = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            tokio::time::sleep(Duration::from_secs(5)).await;
            let l = tokio::net::TcpListener::bind(addr).await.unwrap();
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                let mut req = [0u8; 2048];
                let n = s.read(&mut req).await.unwrap_or(0);
                let b = if req[..n].windows(5).any(|w| w == b"/half") { &half } else { &whole };
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b.len()).as_bytes()).await;
                let _ = s.write_all(b).await;
            }
        });
        let pl = MediaPlaylist {
            init_url: None,
            segments: vec![format!("http://{addr}/a"), format!("http://{addr}/half"), format!("http://{addr}/b")],
            durations: vec![4.0; 3],
        };
        let config = AudioConfig { aot: 2, freq_index: 3, channels: 1 };
        let info: crate::source::SourceInfo = serde_json::from_value(serde_json::json!({
            "platform": "chzzk", "video_id": "1", "url": "", "title": "", "channel": "", "duration": 12.0, "container": "ts",
            "variants": [], "audio_variant": 0, "notes": [],
            "catalog": { "type": null, "channel": { "id": null, "name": null, "extra_id": null }, "published_at": null, "category": null, "tags": [], "thumbnail": null, "adult": null, "view_count": null }
        }))
        .unwrap();
        let http = Http::new(&[], None);
        let src = Source {
            info,
            playlist: pl,
            init: Vec::new(),
            audio_fallbacks: Vec::new(),
            token_query: None,
            head_hint: 0,
            warm_head: false,
            default_workers: 2,
            // the AAC config comes from here, so nothing is fetched before the
            // segment tasks; its (empty) sample table falls back to the TS
            progressive: Some(Progressive {
                url: format!("http://{addr}/mp4"),
                size: 0,
                audio: Arc::new(mp4::ProgressiveAudio { config, samples: Vec::new(), skip: 0 }),
            }),
            raw: serde_json::Value::Null,
            http,
        };
        let out = std::env::temp_dir().join(format!("cliper-extract-{}.aac", std::process::id()));
        let notes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let n2 = notes.clone();
        let progress: ProgressFn = Arc::new(move |p: Progress| n2.lock().unwrap().extend(p.note.map(|n| n.code)));
        let r = extract_audio(&src, &out, &ExtractOptions::default(), progress, CancellationToken::new()).await.unwrap();
        let _ = std::fs::remove_file(&out);
        assert!(r.index.frames.iter().all(|&f| (170..=205).contains(&f)), "{:?}", r.index.frames);
        let notes = notes.lock().unwrap();
        assert!(notes.iter().any(|n| n == "offline_wait") && notes.iter().any(|n| n == "silent_segments"), "{notes:?}");
    }

    #[test]
    fn progressive_split_matches_ts() {
        // chzzk 15580393 (4 s segments, 2048 priming samples): TS demux gave 187, 187, 188, …
        let s = super::progressive_split(&[4.0; 4], 2048, 48000, 900);
        assert_eq!(s, vec![0, 187, 374, 562, 900]);
    }
}
