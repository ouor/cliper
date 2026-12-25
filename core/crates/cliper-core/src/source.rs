//! Platform-agnostic description of a resolved VOD (port of `source.py`, extended
//! with every variant so video can later be fetched at any rendition).

use serde::{Deserialize, Serialize};

use crate::hls::m3u8::{self, MediaPlaylist, Variant};
use crate::http::{Http, NetError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Chzzk,
    Soop,
    /// a recording on this PC (e.g. OBS) — `SourceInfo.url` is its path
    Local,
}

impl Platform {
    pub fn as_str(&self) -> &'static str {
        match self {
            Platform::Chzzk => "chzzk",
            Platform::Soop => "soop",
            Platform::Local => "local",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
#[serde(rename_all = "lowercase")]
pub enum Container {
    /// fragmented MP4 (moof/mdat) — audio runs range-fetchable
    Fmp4,
    /// MPEG-TS — audio PID interleaved, whole segment needed (unless the audio
    /// comes from [`Source::progressive`])
    Ts,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Channel {
    pub id: Option<String>,
    pub name: Option<String>,
    pub extra_id: Option<serde_json::Value>,
}

/// Normalized catalog fields (metadata sidecar `source` block, docs/06).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct Catalog {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub channel: Channel,
    pub published_at: Option<String>,
    pub category: Option<String>,
    pub tags: Vec<String>,
    pub thumbnail: Option<String>,
    pub adult: Option<bool>,
    pub view_count: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    #[error("unrecognized VOD reference {0:?} — use a chzzk/sooplive URL, a chzzk number, or 'soop:<titleNo>'")]
    Unrecognized(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    AuthRequired(String),
    #[error("{0}")]
    Malformed(String),
    #[error(transparent)]
    Net(#[from] NetError),
}

/// Serializable snapshot of a resolved VOD (stored in project.json).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct SourceInfo {
    pub platform: Platform,
    pub video_id: String,
    pub url: String,
    pub title: String,
    pub channel: String,
    /// seconds, from metadata (0 if unknown)
    pub duration: f64,
    pub container: Container,
    pub variants: Vec<Variant>,
    /// index into `variants` used for audio extraction
    pub audio_variant: usize,
    pub catalog: Catalog,
    /// English remarks for logs / the CLI (UIs: use `notices`)
    pub notes: Vec<String>,
    /// the same remarks as codes: `multipart {parts}` (SOOP: only the first
    /// part is processed), `multitrack {tracks}` (local: pick settings.audio_track),
    /// `audio_only` (local: no video, export as audio)
    #[serde(default)]
    pub notices: Vec<crate::progress::Note>,
    /// local recordings: audio streams in file order (`settings.audio_track` indexes this)
    #[serde(default)]
    pub audio_tracks: Vec<AudioTrack>,
    /// local recordings: tells this file from another one saved under the same
    /// name later (see `local::fingerprint`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts", ts(optional))]
    pub fingerprint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(export))]
pub struct AudioTrack {
    /// audio stream number (0 = first audio stream)
    pub index: u32,
    pub codec: String,
    pub channels: u32,
    pub title: Option<String>,
    pub language: Option<String>,
}

/// chzzk general VOD: the faststart progressive MP4 that carries the same AAC
/// frames as the TS segments. Its sample table lets the audio be range-fetched
/// (a few % of the bytes) instead of downloading whole TS segments.
#[derive(Clone)]
pub struct Progressive {
    pub url: String,
    /// file size in bytes (0 if unknown)
    pub size: u64,
    pub audio: std::sync::Arc<crate::hls::mp4::ProgressiveAudio>,
}

#[derive(Clone)]
pub struct AudioFallback {
    pub playlist: MediaPlaylist,
    /// init segment (fMP4) — track ids / AAC config can differ per variant
    pub init: Vec<u8>,
}

/// A resolved VOD: metadata + the audio variant's playlist and a live HTTP client.
#[derive(Clone)]
pub struct Source {
    pub info: SourceInfo,
    pub playlist: MediaPlaylist,
    pub init: Vec<u8>,
    /// other variants (same segmentation) to pull a segment's audio from when the
    /// primary's CDN copy is broken, most preferred first
    pub audio_fallbacks: Vec<AudioFallback>,
    /// query string to propagate to variant/segment URLs (chzzk TS token)
    pub token_query: Option<String>,
    /// bytes fetched up-front per fragment (covers the moof)
    pub head_hint: u64,
    /// HEAD each fMP4 segment before its first Range GET (see [`Http::warm`]):
    /// needed where a cold Range GET can poison the edge cache (chzzk).
    pub warm_head: bool,
    pub default_workers: usize,
    /// where the audio is range-fetched from instead of `playlist` (TS only)
    pub progressive: Option<Progressive>,
    pub raw: serde_json::Value,
    pub http: Http,
}

impl Source {
    /// Media playlist of any variant (for video fetching).
    pub async fn variant_playlist(&self, idx: usize) -> Result<MediaPlaylist, ResolveError> {
        let v = self
            .info
            .variants
            .get(idx)
            .ok_or_else(|| ResolveError::Malformed(format!("no variant #{idx}")))?;
        if idx == self.info.audio_variant {
            return Ok(self.playlist.clone());
        }
        let text = self.http.get_text(&v.url).await?;
        Ok(m3u8::parse_media(&text, &v.url, self.token_query.as_deref()))
    }

    /// Variant index best matching a target height (`None` = highest).
    pub fn pick_variant(&self, height: Option<u32>) -> usize {
        pick_variant(&self.info.variants, height)
    }
}

/// Load `variants[idx]`'s playlist (+ init) as an audio fallback if its
/// segmentation matches `primary`.
pub async fn load_fallback(
    http: &Http,
    variant: &Variant,
    primary: &MediaPlaylist,
    token_query: Option<&str>,
) -> Option<AudioFallback> {
    let text = http.get_text(&variant.url).await.ok()?;
    let playlist = m3u8::parse_media(&text, &variant.url, token_query);
    if playlist.segments.len() != primary.segments.len() {
        return None;
    }
    let init = match &playlist.init_url {
        Some(u) => http.get_bytes(u).await.ok()?,
        None => Vec::new(),
    };
    Some(AudioFallback { playlist, init })
}

pub fn pick_variant(variants: &[Variant], height: Option<u32>) -> usize {
    let best = |it: &mut dyn Iterator<Item = (usize, &Variant)>, key: &dyn Fn(&Variant) -> i64| {
        it.min_by_key(|(_, v)| key(v)).map(|(i, _)| i)
    };
    match height {
        None => best(&mut variants.iter().enumerate(), &|v| -(v.pixels() as i64)).unwrap_or(0),
        Some(h) => {
            let below: Vec<(usize, &Variant)> = variants.iter().enumerate().filter(|(_, v)| v.height <= h).collect();
            let pool: Vec<(usize, &Variant)> = if below.is_empty() { variants.iter().enumerate().collect() } else { below };
            best(&mut pool.into_iter(), &|v| (v.height as i64 - h as i64).abs()).unwrap_or(0)
        }
    }
}
