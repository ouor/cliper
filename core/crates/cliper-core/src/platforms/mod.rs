//! Platform registry — maps a VOD reference (URL / id) to a discovery adapter.

pub mod chzzk;
pub mod soop;

use std::collections::BTreeMap;

use crate::source::{Platform, ResolveError, Source};

/// Most specific first: soop needs an explicit URL/prefix, chzzk catches bare numbers.
pub fn detect(video: &str) -> Result<(Platform, String), ResolveError> {
    if let Some(id) = soop::matches(video) {
        return Ok((Platform::Soop, id));
    }
    if let Some(id) = chzzk::matches(video) {
        return Ok((Platform::Chzzk, id));
    }
    Err(ResolveError::Unrecognized(video.to_string()))
}

pub async fn resolve(video: &str, cookies: Option<&BTreeMap<String, String>>) -> Result<Source, ResolveError> {
    let (platform, id) = detect(video)?;
    let own = cookies.map(|c| crate::cookies::for_platform(c, platform.as_str())).filter(|c| !c.is_empty());
    let cookies = own.as_ref();
    match platform {
        Platform::Chzzk => chzzk::resolve(&id, cookies).await,
        Platform::Soop => soop::resolve(&id, cookies).await,
        Platform::Local => Err(ResolveError::Unrecognized(video.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_in_any_case() {
        for (x, want) in [
            ("https://CHZZK.naver.com/Video/123", (Platform::Chzzk, "123")),
            ("Chzzk:123", (Platform::Chzzk, "123")),
            ("SOOP:208278235", (Platform::Soop, "208278235")),
            ("HTTPS://VOD.SoopLive.com/player/208278235", (Platform::Soop, "208278235")),
        ] {
            let (p, id) = detect(x).unwrap();
            assert_eq!((p.as_str(), id.as_str()), (want.0.as_str(), want.1), "{x}");
        }
    }
}
