use crate::lyrics_fetch::{LyricsFetcher, LyricsFetcherErr};

use tracing::debug;

use serde::{Deserialize, Serialize};
use tracing::trace;

static LRC_USER_AGENT: &str = concat!(
    env!("CARGO_PKG_NAME"),
    "/",
    env!("CARGO_PKG_VERSION"),
    " (github.com/ATantalizedLion/LyricsOverlay)"
);
const LRC_LIB_URL: &str = "https://lrclib.net/api/get";
const LRC_LIB_SEARCH_URL: &str = "https://lrclib.net/api/search";

#[derive(Deserialize, Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(super) struct LRCOkResponse {
    /// LRC ID
    pub id: usize,
    #[serde(default)]
    pub track_name: String,
    #[serde(default)]
    pub artist_name: String,
    // `null` for some entries, which a bare `String` would reject
    #[serde(default)]
    pub album_name: Option<String>,
    #[serde(default)]
    pub duration: f32,
    #[serde(default)]
    pub instrumental: bool,
    // Both are `null` in the API response, not just absent/empty, when unavailable -
    // a bare `String` here would fail to deserialize the whole response.
    pub plain_lyrics: Option<String>,
    pub synced_lyrics: Option<String>,
}

impl LyricsFetcher {
    pub(super) async fn request_track_lrc(
        &self,
        duration_sec: &f64,
        track_name: &str,
        artist_name: &str,
        album_name: &str,
    ) -> Result<LRCOkResponse, LyricsFetcherErr> {
        // Windows doesn't always report a duration, and `/api/get` only matches on one
        if *duration_sec <= 0.0 {
            return self.search_track_lrc(track_name, artist_name).await;
        }

        // Passed as query pairs so `&`, `#`, `+` etc. in names get escaped
        let duration = duration_sec.to_string();
        let url = reqwest::Url::parse_with_params(
            LRC_LIB_URL,
            &[
                ("artist_name", artist_name),
                ("track_name", track_name),
                ("album_name", album_name),
                ("duration", duration.as_str()),
            ],
        )
        .expect("valid url");
        let response: reqwest::Response = self
            .client
            .get(url)
            .header("User-Agent", LRC_USER_AGENT)
            .send()
            .await?;
        debug!("Response for track request: {:?}", response);

        if response.status().as_u16() == 404 {
            return Err(LyricsFetcherErr::SongLyricsNotFound());
        }

        let text = response.error_for_status()?.text().await?;
        trace!("Response body: {:?}", text);

        let lyrics: LRCOkResponse = serde_json::from_str(&text)?;

        trace!("Lyrics: {:?}", lyrics);

        Ok(lyrics)
    }

    /// Looks a track up by name only, for when there's no duration to match on. Takes
    /// the first result with synced lyrics, else the first with any lyrics.
    async fn search_track_lrc(
        &self,
        track_name: &str,
        artist_name: &str,
    ) -> Result<LRCOkResponse, LyricsFetcherErr> {
        let url = reqwest::Url::parse_with_params(
            LRC_LIB_SEARCH_URL,
            &[("track_name", track_name), ("artist_name", artist_name)],
        )
        .expect("valid url");
        let text = self
            .client
            .get(url)
            .header("User-Agent", LRC_USER_AGENT)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        let results: Vec<LRCOkResponse> = serde_json::from_str(&text)?;
        pick_search_result(results).ok_or(LyricsFetcherErr::SongLyricsNotFound())
    }
}

fn has_text(lyrics: Option<&String>) -> bool {
    lyrics.is_some_and(|s| !s.trim().is_empty())
}

fn pick_search_result(mut results: Vec<LRCOkResponse>) -> Option<LRCOkResponse> {
    let index = results
        .iter()
        .position(|r| has_text(r.synced_lyrics.as_ref()))
        .or_else(|| {
            results
                .iter()
                .position(|r| has_text(r.plain_lyrics.as_ref()))
        })?;
    Some(results.swap_remove(index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_prefers_synced_lyrics() {
        let results: Vec<LRCOkResponse> = serde_json::from_str(
            r#"[
                {"id": 1, "trackName": "a", "artistName": "b", "albumName": null,
                 "duration": 10.0, "instrumental": false,
                 "plainLyrics": "plain", "syncedLyrics": null},
                {"id": 2, "trackName": "a", "artistName": "b", "albumName": "c",
                 "duration": 10.0, "instrumental": false,
                 "plainLyrics": "plain", "syncedLyrics": "[00:01.00]synced"}
            ]"#,
        )
        .unwrap();
        assert_eq!(pick_search_result(results).unwrap().id, 2);
        assert!(pick_search_result(vec![]).is_none());
    }
}
